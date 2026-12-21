// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::collections::{BTreeMap, BTreeSet, VecDeque, hash_map::DefaultHasher};
use std::hash::Hasher;
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::auxflash::{AuxFlash, AuxFlashData, build_auxflash};

/// A `RawConfig` represents an `app.toml` file that has been deserialized,
/// but may not be ready for use.  In particular, we use the `chip` field
/// to load a second file containing peripheral register addresses.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct RawConfig {
    name: String,
    target: String,
    board: String,
    chip: String,
    mmio: Option<MmioConfig>,
    #[serde(default)]
    epoch: u32,
    #[serde(default)]
    version: u32,
    memory: Option<String>,
    #[serde(default = "default_ram_name")]
    default_ram: String,
    #[serde(default)]
    image_names: Vec<String>,
    #[serde(default)]
    signing: Option<RoTMfgSettings>,
    stacksize: Option<u32>,
    kernel: Kernel,
    tasks: IndexMap<String, Task>,
    #[serde(default)]
    extratext: IndexMap<String, Peripheral>,
    config: Option<ordered_toml::Value>,
    auxflash: Option<AuxFlash>,
    caboose: Option<CabooseConfig>,
}

pub const DEFAULT_RAM_NAME: &str = "ram";
fn default_ram_name() -> String {
    DEFAULT_RAM_NAME.to_owned()
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct MmioConfig {
    pub peripheral_region: String,
    pub register_map: PathBuf,
}

#[derive(Clone, Debug)]
pub struct MmioData {
    /// Name of the peripheral region containing all MMIO peripherals
    pub peripheral_region: String,
    pub base_address: u32,
    pub register_map: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub name: String,
    pub target: String,
    pub board: String,
    pub chip: String,
    pub epoch: u32,
    pub mmio: Option<MmioData>,
    pub version: u32,
    pub image_names: Vec<String>,
    pub signing: Option<RoTMfgSettings>,
    pub stacksize: Option<u32>,
    pub default_ram: String,
    pub kernel: Kernel,
    pub outputs: IndexMap<String, Vec<Output>>,
    pub tasks: IndexMap<String, Task>,
    pub peripherals: IndexMap<String, Peripheral>,
    pub extratext: IndexMap<String, Peripheral>,
    pub config: Option<ordered_toml::Value>,
    pub buildhash: u64,
    pub app_toml_path: PathBuf,
    /// Fully expanded manifest file, with all patches applied
    pub app_config: String,
    pub auxflash: Option<AuxFlashData>,
    pub caboose: Option<CabooseConfig>,
}

impl Config {
    pub fn archive_name(&self, image_name: &str) -> String {
        assert!(
            self.image_names.iter().any(|s| s == image_name),
            "cannot build archive name for image {image_name:?}: expected one of {:?}",
            self.image_names,
        );
        format!("build-{}-image-{}.zip", self.name, image_name)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CabooseConfig {
    /// List of tasks that are allowed to access the caboose
    #[serde(default)]
    pub tasks: Vec<String>,

    /// Name of the memory region in which the caboose is placed
    ///
    /// (this is almost certainly "flash")
    pub region: String,

    /// Size of the caboose
    ///
    /// The system reserves two words (8 bytes) for the size and marker, so the
    /// user-accessible space is 8 bytes less than this value.
    pub size: u32,
}

impl Config {
    pub fn from_file(cfg: &Path) -> Result<Self> {
        Self::from_file_with_hasher(cfg, DefaultHasher::new())
    }

    fn from_file_with_hasher(
        cfg: &Path,
        mut hasher: DefaultHasher,
    ) -> Result<Self> {
        let doc =
            read_and_flatten_toml(cfg, &mut hasher, &mut BTreeSet::new())?;
        let cfg_contents = doc.to_string();

        let toml: RawConfig = toml::from_str(&cfg_contents)?;
        if toml.tasks.contains_key("kernel") {
            bail!("'kernel' is reserved and cannot be used as a task name");
        }

        for (name, size) in &toml.kernel.requires {
            if !size.is_multiple_of(4) {
                bail!("kernel region '{name}' not a multiple of 4: {size}");
            }
        }

        // The app.toml must include a `chip` key, which defines the peripheral
        // register map in a separate file.  We load it then accumulate that
        // file in the buildhash.
        let mut peripherals: IndexMap<String, Peripheral> = {
            let chip_file =
                cfg.parent().unwrap().join(&toml.chip).join("chip.toml");
            let chip_contents = std::fs::read(chip_file)?;
            hasher.write(&chip_contents);
            toml::from_str(std::str::from_utf8(&chip_contents)?)?
        };

        // The manifest may also include a `mmio` key, which defines extra
        // memory-mapped peripherals attached over a memory bus
        let mmio = if let Some(mmio) = &toml.mmio {
            let Some(p) = peripherals.get(&mmio.peripheral_region) else {
                bail!(
                    "could not find peripheral region '{}'",
                    mmio.peripheral_region
                );
            };
            let base_address = p.address;
            use build_fpga_regmap::Node;

            let mmio_file = cfg.parent().unwrap().join(&mmio.register_map);
            let mmio_contents = std::fs::read(&mmio_file)?;
            hasher.write(&mmio_contents);

            let root: Node =
                serde_json::from_str(std::str::from_utf8(&mmio_contents)?)
                    .with_context(|| {
                        format!(
                            "failed to read MMIO register map at {:?}",
                            mmio.register_map
                        )
                    })?;

            let Node::Addrmap { children, .. } = root else {
                bail!("top-level node is not addrmap");
            };
            for p in children.iter() {
                let Node::Addrmap {
                    inst_name,
                    addr_offset,
                    addr_span_bytes,
                    ..
                } = &p
                else {
                    bail!("second-level node must be Addrmap");
                };
                let address = *addr_offset as u32 + base_address;
                let size: u32 = addr_span_bytes
                    .ok_or_else(|| {
                        anyhow!(
                            "mmio peripheral {inst_name} must \
                             include `addr_span_bytes`"
                        )
                    })?
                    .next_power_of_two()
                    .try_into()
                    .unwrap();
                let size = size.max(32); // min MPU size for STM32H7
                if !address.is_multiple_of(size) {
                    bail!(
                        "address of mmio peripheral `{inst_name}` \
                         ({address:#x}) is not a multiple of its size \
                         ({size:#x})"
                    );
                }
                peripherals.insert(
                    format!("mmio_{inst_name}"),
                    Peripheral {
                        address,
                        size,
                        interrupts: BTreeMap::new(),
                    },
                );
            }
            Some(MmioData {
                peripheral_region: mmio.peripheral_region.clone(),
                base_address,
                register_map: mmio_file.canonicalize()?,
            })
        } else {
            None
        };

        let outputs: IndexMap<String, Vec<Output>> = {
            let fname = if let Some(n) = toml.memory {
                n
            } else {
                "memory.toml".to_string()
            };
            let chip_file = cfg.parent().unwrap().join(&toml.chip).join(fname);
            let chip_contents =
                std::fs::read(&chip_file).with_context(|| {
                    format!("reading chip file {}", chip_file.display())
                })?;
            hasher.write(&chip_contents);
            toml::from_str(std::str::from_utf8(&chip_contents)?)?
        };

        let buildhash = hasher.finish();

        let img_names = if toml.image_names.is_empty() {
            vec!["default".to_string()]
        } else {
            toml.image_names
        };

        // Build the auxiliary flash data so that we can inject it as an
        // environmental variable in the build system.
        let auxflash = match &toml.auxflash {
            Some(a) => Some(build_auxflash(a)?),
            None => None,
        };

        // Remap from "ram" to a specific region in `kernel.requires` and task
        // `max-sizes` maps.
        let mut kernel = toml.kernel;
        let remap = |regions: &mut IndexMap<String, u32>,
                     ram_region: &str,
                     desc: &str| {
            if let Some(ram_allot) = regions.remove(DEFAULT_RAM_NAME) {
                let conflict = regions.insert(ram_region.to_owned(), ram_allot);
                if conflict.is_some() {
                    bail!(
                        "cannot include both `{DEFAULT_RAM_NAME}` and default \
                         ram region `{ram_region}` in {desc}"
                    );
                }
            }
            Ok(())
        };
        let kernel_ram_region =
            kernel.default_ram.as_ref().unwrap_or(&toml.default_ram);
        remap(&mut kernel.requires, kernel_ram_region, "kernel `requires`")?;
        let mut tasks = toml.tasks;
        for (name, task) in tasks.iter_mut() {
            let task_ram_region =
                task.default_ram.as_ref().unwrap_or(&toml.default_ram);
            remap(
                &mut task.max_sizes,
                task_ram_region,
                &format!("`max-sizes` for {name}"),
            )?;
        }

        Ok(Config {
            name: toml.name,
            target: toml.target,
            board: toml.board,
            image_names: img_names,
            chip: toml.chip,
            mmio,
            epoch: toml.epoch,
            version: toml.version,
            signing: toml.signing,
            stacksize: toml.stacksize,
            default_ram: toml.default_ram,
            kernel,
            outputs,
            tasks,
            peripherals,
            extratext: toml.extratext,
            config: toml.config,
            auxflash,
            buildhash,
            app_toml_path: cfg.to_owned(),
            app_config: cfg_contents,
            caboose: toml.caboose,
        })
    }

    pub fn task_name_suggestion(&self, name: &str) -> String {
        // Suggest only for very small differences
        // High number can result in inaccurate suggestions for short queries e.g. `rls`
        const MAX_DISTANCE: usize = 3;

        let mut scored: Vec<_> = self
            .tasks
            .keys()
            .filter_map(|s| {
                let distance = strsim::damerau_levenshtein(name, s);
                if distance <= MAX_DISTANCE {
                    Some((distance, s))
                } else {
                    None
                }
            })
            .collect();
        scored.sort();
        let mut out = format!("'{name}' is not a valid task name.");
        if let Some((_, s)) = scored.first() {
            out.push_str(&format!(" Did you mean '{s}'?"));
        }
        out
    }

    /// Returns a map of memory name -> range for a specific image name
    ///
    /// This is useful when allocating memory for tasks
    pub fn memories(
        &self,
        image_name: &str,
    ) -> Result<IndexMap<String, Range<u32>>> {
        self.outputs
            .iter()
            .map(|(name, out)| {
                let region : Vec<&Output>= out.iter().filter(
                    |o| o.name == *image_name
                ).collect();
                if region.len() > 1 {
                    bail!("Multiple regions defined for image {image_name}");
                }

                if region.is_empty() {
                    bail!("Missing region for {name} in image {image_name}");
                }

                let r = region[0];

                r.address
                    .checked_add(r.size)
                    .ok_or_else(|| {
                        anyhow!(
                            "output {}: address {:08x} size {:x} would overflow",
                            name,
                            r.address,
                            r.size
                        )
                    })
                    .map(|end| (name.clone(), r.address..end))
            })
            .collect()
    }

    pub fn all_regions(
        &self,
        region: String,
    ) -> Result<IndexMap<String, Range<u32>>> {
        let outputs: &Vec<Output> = self
            .outputs
            .get(&region)
            .ok_or_else(|| anyhow!("couldn't find region {region}"))?;
        let mut memories: IndexMap<String, Range<u32>> = IndexMap::new();

        for o in outputs {
            memories.insert(o.name.clone(), o.address..o.address + o.size);
        }

        Ok(memories)
    }

    /// Calculates the output region which contains the given address
    pub fn output_region(&self, vaddr: u64) -> Option<&str> {
        let vaddr = u32::try_from(vaddr).ok()?;
        self.outputs
            .iter()
            .find(|(_name, out)| {
                out.iter()
                    .any(|o| vaddr >= o.address && vaddr < o.address + o.size)
            })
            .map(|(name, _out)| name.as_str())
    }

    fn mpu_alignment(&self) -> MpuAlignment {
        // ARMv6-M and ARMv7-M require that memory regions be a power of two.
        // ARMv8-M does not.
        match self.target.as_str() {
            "thumbv8m.main-none-eabihf" => MpuAlignment::Chunk(32),
            "thumbv7em-none-eabihf" | "thumbv6m-none-eabi" => {
                MpuAlignment::PowerOfTwo
            }
            t => panic!("Unknown mpu requirements for target '{t}'"),
        }
    }

    /// Checks whether the given chip's MPU requires power-of-two sized regions
    pub fn mpu_power_of_two_required(&self) -> bool {
        self.mpu_alignment() == MpuAlignment::PowerOfTwo
    }

    /// Suggests an appropriate size for the given task (or "kernel"), given
    /// its true size and a number of available regions.  The size depends on
    /// MMU implementation, dispatched based on the `target` in the config file.
    ///
    /// The returned `Vec<u64>` always has the largest value first.
    pub fn suggest_memory_region_size(
        &self,
        name: &str,
        size: u64,
        regions: usize,
    ) -> VecDeque<u64> {
        match name {
            "kernel" => {
                // Nearest chunk of 16
                [size.next_multiple_of(16)].into_iter().collect()
            }
            _ => self
                .mpu_alignment()
                .suggest_memory_region_size(size, regions),
        }
    }

    /// Returns the desired alignment for a task memory region. This is
    /// dependent on the processor's MMU.
    pub fn task_memory_alignment(&self, size: u32) -> u32 {
        self.mpu_alignment().memory_region_alignment(size)
    }

    pub fn check_image_name(&self, name: &String) -> bool {
        self.image_names.contains(name)
    }

    pub fn extern_regions_for(
        &self,
        task: &str,
        image_name: &str,
    ) -> Result<IndexMap<String, Range<u32>>> {
        let extern_regions = &self
            .tasks
            .get(task)
            .ok_or_else(|| anyhow!("no such task {task}"))?
            .extern_regions;
        self.get_extern_regions(extern_regions, image_name)
    }

    pub fn kernel_extern_regions(
        &self,
        image_name: &str,
    ) -> Result<IndexMap<String, Range<u32>>> {
        let extern_regions = self
            .kernel
            .extern_regions
            .iter()
            .map(|r| r.region.clone())
            .collect::<Vec<_>>();
        self.get_extern_regions(&extern_regions, image_name)
    }

    fn get_extern_regions(
        &self,
        extern_regions: &[String],
        image_name: &str,
    ) -> Result<IndexMap<String, Range<u32>>> {
        extern_regions
            .iter()
            .map(|r| {
                let mut regions = self
                    .outputs
                    .get(r)
                    .ok_or_else(|| anyhow!("invalid extern region {r}"))?
                    .iter()
                    .filter(|o| o.name == image_name);
                let out = regions.next().expect("no extern region for name");
                if regions.next().is_some() {
                    bail!("multiple extern {r} regions for name {image_name}");
                }
                Ok((r.to_owned(), out.address..out.address + out.size))
            })
            .collect::<Result<IndexMap<String, Range<u32>>>>()
    }

    /// Returns the default RAM region for the kernel
    pub fn kernel_ram_region(&self) -> &str {
        self.kernel
            .default_ram
            .as_ref()
            .unwrap_or(&self.default_ram)
    }

    /// Returns the default RAM region for a task
    pub fn task_ram_region(&self, task: &str) -> &str {
        self.tasks[task]
            .default_ram
            .as_ref()
            .unwrap_or(&self.default_ram)
    }
}

/// Represents an MPU's desired alignment strategy
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum MpuAlignment {
    /// Regions should be power-of-two sized and aligned
    PowerOfTwo,
    /// Regions should be aligned to chunks with a particular granularity
    Chunk(u64),
}

impl MpuAlignment {
    /// Suggests a minimal memory region size fitting the given number of bytes
    ///
    /// If multiple regions are available, then we may use them for efficiency.
    /// The resulting `Vec` is guaranteed to have the largest value first.
    fn suggest_memory_region_size(
        &self,
        mut size: u64,
        regions: usize,
    ) -> VecDeque<u64> {
        match self {
            MpuAlignment::PowerOfTwo => {
                const MIN_MPU_REGION_SIZE: u64 = 32;
                let mut out = VecDeque::new();
                for _ in 0..regions {
                    let s =
                        (size.next_power_of_two() / 2).max(MIN_MPU_REGION_SIZE);
                    out.push_back(s);
                    size = size.saturating_sub(s);
                    if size == 0 {
                        break;
                    }
                }
                if size > 0 {
                    if let Some(s) = out.back_mut() {
                        *s *= 2;
                    } else {
                        out.push_back(size.next_power_of_two());
                    }
                }
                // Merge duplicate regions at the end
                while out.len() >= 2 {
                    let n = out.len();
                    if out[n - 1] == out[n - 2] {
                        out.pop_back();
                        *out.back_mut().unwrap() *= 2;
                    } else {
                        break;
                    }
                }
                // Split the initial (largest) region into as many smaller
                // regions as we can fit.  This doesn't change total size, but
                // can make alignment more flexible, since smaller regions have
                // less stringent alignment requirements.
                while out[0] > MIN_MPU_REGION_SIZE {
                    let largest = out[0];
                    let n = out.iter().filter(|c| **c == largest).count();
                    if out.len() + n > regions {
                        break;
                    }
                    // Replace `n` instances of `largest` at the start of `out`
                    // with `n * 2` instances of `largest / 2`
                    for _ in 0..n {
                        out.pop_front();
                    }
                    for _ in 0..n * 2 {
                        out.push_front(largest / 2);
                    }
                }
                out
            }
            MpuAlignment::Chunk(c) => {
                [size.next_multiple_of(*c)].into_iter().collect()
            }
        }
    }
    /// Returns the desired alignment for a region of a particular size
    fn memory_region_alignment(&self, size: u32) -> u32 {
        match self {
            MpuAlignment::PowerOfTwo => {
                assert!(size.is_power_of_two());
                size
            }
            MpuAlignment::Chunk(c) => (*c).try_into().unwrap(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct RoTMfgSettings {
    pub certs: lpc55_sign::signed_image::CertConfig,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Kernel {
    pub name: String,
    pub requires: IndexMap<String, u32>,
    pub stacksize: Option<u32>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub no_default_features: bool,
    #[serde(default)]
    pub extern_regions: Vec<KernelExternRegion>,
    #[serde(default)]
    pub default_ram: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct KernelExternRegion {
    pub region: String,
    pub shared: bool,
}

fn default_name() -> String {
    "default".to_string()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Output {
    #[serde(default = "default_name")]
    pub name: String,
    pub address: u32,
    pub size: u32,
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub write: bool,
    #[serde(default)]
    pub execute: bool,
    #[serde(default)]
    pub dma: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Peripheral {
    pub address: u32,
    pub size: u32,
    #[serde(default)]
    pub interrupts: BTreeMap<String, u32>,
}

pub use toml_task::Task;

/// Stores arguments and environment variables to run on a particular task.
pub struct BuildConfig<'a> {
    pub crate_name: String,

    /// File written by the compiler
    pub out_path: PathBuf,

    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,

    /// The Cargo workspace that this crate is built in.
    pub workspace: BuildWorkspace<'a>,

    /// Sysroot to a specific Rust installation
    ///
    /// `cargo` is called from the sysroot instead of using the system façade
    /// (which may go through `rustup`).  This saves a few hundred milliseconds
    /// per `cargo` invocation.
    pub sysroot: &'a Path,
}

/// The Hubris workspace, as seen from an out-of-tree project.
///
/// Cargo can only select the features of packages in the workspace that it is
/// run in, so tasks whose crates are in the Hubris repo have to be built in
/// THAT workspace. This allows them to get Hubris's own profiles, patches and
/// lockfile.
///
/// Although cargo is *invoked* in the context of the hubris workspace, no
/// changes are made in that folder (including lockfiles or target/ output).
/// We pass `--locked` to ensure the lockfile isn't modified, and `target_dir`
/// is used to control where the artifacts of building the hubris crate are
/// placed.
pub struct HubrisWorkspace {
    /// Absolute path to the root of the Hubris checkout.
    pub dir: PathBuf,

    /// Path to the Hubris checkout's top-level `Cargo.toml`.
    pub manifest_path: PathBuf,

    /// Absolute path to this workspace's target directory, which is inside the
    /// project's (at [`Self::TARGET_SUBDIR`]).
    pub target_dir: PathBuf,

    /// Metadata for the Hubris workspace, used to find its packages.
    pub metadata: cargo_metadata::Metadata,
}

impl HubrisWorkspace {
    /// Name of this workspace's target directory, inside the project's `target`
    /// directory.
    pub const TARGET_SUBDIR: &str = "hubris-workspace";
}

/// Where is the Hubris checkout, relative to the project being built.
#[allow(clippy::large_enum_variant)]
pub enum HubrisCheckout {
    /// The project is the Hubris checkout itself.
    InTree,
    /// The project is outside the Hubris checkout (at the given workspace).
    External(HubrisWorkspace),
}

impl HubrisCheckout {
    /// Finds the Hubris checkout that the project's `kern` dependency comes
    /// from, and checks that the other core crates come from it too.
    ///
    /// See `package.metadata.hubris` in `Cargo.toml`s.
    ///
    /// `project` is the metadata of the workspace in the current directory.
    pub fn load(project: &cargo_metadata::Metadata) -> Result<Self> {
        let kern = project
            .packages
            .iter()
            .find(|p| p.name.as_str() == "kern")
            .context(
                "could not find the Hubris checkout, because no crate in \
                 this workspace depends on `kern`",
            )?;
        if project.workspace_members.contains(&kern.id) {
            check_core_crates(project, project)?;
            return Ok(Self::InTree);
        }

        // Given a workspace member's manifest, Cargo loads the whole
        // workspace, so this also tells us where the root is.
        //
        // `cargo metadata` potentially updates `Cargo.lock`, so we pass
        // `--locked` to avoid this.
        let metadata = cargo_metadata::MetadataCommand::new()
            .manifest_path(&kern.manifest_path)
            .other_options(vec!["--locked".to_string()])
            .exec()
            .with_context(|| {
                format!(
                    "could not load the Hubris workspace containing {}",
                    kern.manifest_path
                )
            })?;
        check_core_crates(project, &metadata)?;

        let dir = dunce::canonicalize(&metadata.workspace_root)?;
        let project_dir = dunce::canonicalize(&project.workspace_root)?;
        Ok(Self::External(HubrisWorkspace {
            manifest_path: dir.join("Cargo.toml"),
            dir,
            target_dir: project_dir
                .join("target")
                .join(HubrisWorkspace::TARGET_SUBDIR),
            metadata,
        }))
    }

    /// Returns the root of the Hubris checkout.
    pub fn dir(&self) -> &Path {
        match self {
            // `xtask` always runs in the root of the project.
            Self::InTree => Path::new("."),
            Self::External(workspace) => &workspace.dir,
        }
    }
}

/// Checks that every core crate the project uses is the one in the Hubris
/// checkout.
///
/// Core crates rely on matching versions of each other (e.g. for the syscall
/// ABI, or the environment variables that `xtask` passes to build scripts).
///
/// This checks any crate with `core = true` set in `[package.metadata.hubris]`.
fn check_core_crates(
    project: &cargo_metadata::Metadata,
    hubris: &cargo_metadata::Metadata,
) -> Result<()> {
    let is_marked = |p: &cargo_metadata::Package| {
        p.metadata["hubris"]["core"].as_bool() == Some(true)
    };
    let hubris_core: BTreeMap<&str, &cargo_metadata::Package> = hubris
        .workspace_packages()
        .into_iter()
        .filter(|p| is_marked(p))
        .map(|p| (p.name.as_str(), p))
        .collect();
    if hubris_core.is_empty() {
        bail!(
            "no core crates found in {}; is it a Hubris checkout that \
             supports out-of-tree projects?",
            hubris.workspace_root
        );
    }

    let mut mismatched = vec![];
    for p in &project.packages {
        // Nothing can link against a package without a library, so a project
        // is allowed to have its own binary crate named `xtask`.
        if !p.targets.iter().any(|t| t.is_lib()) {
            continue;
        }

        // Also match by name, to catch a replacement for a core crate that
        // isn't marked as one.
        let expected = hubris_core.get(p.name.as_str());
        if expected.is_none() && !is_marked(p) {
            continue;
        }
        let matches = match expected {
            Some(e) => {
                dunce::canonicalize(&e.manifest_path)?
                    == dunce::canonicalize(&p.manifest_path)?
            }
            None => false,
        };
        if !matches {
            mismatched.push(format!("  {} from {}", p.name, p.manifest_path));
        }
    }
    if !mismatched.is_empty() {
        mismatched.sort();
        bail!(
            "Hubris's core crates must all come from the same checkout. \
             `kern` is from {}, but these are not:\n{}\n\
             Use the same path, or the same git URL and revision, for every \
             Hubris dependency (and in every `[patch]`)",
            hubris.workspace_root,
            mismatched.join("\n"),
        );
    }
    Ok(())
}

/// The Cargo workspace that one crate is built in.
#[derive(Copy, Clone)]
pub enum BuildWorkspace<'a> {
    /// The local project directory. Can be the `hubris/` workspace itself (for
    /// first party dev), or someone else's project directory.
    Current,
    /// Hubris's workspace, for a task with `workspace = "hubris"` in an
    /// out-of-tree project.
    ExternalHubris(&'a HubrisWorkspace),
}

impl BuildWorkspace<'_> {
    /// Adds arguments and environment that make a `cargo` command run in
    /// this workspace.
    ///
    /// For an external Hubris workspace, the target directory is set with an
    /// env var, because not every subcommand accepts `--target-dir`.
    ///
    /// Passing `--locked` stops Cargo from rewriting the Hubris checkout's
    /// `Cargo.lock` if it's out of date (and potentially somewhere read-only).
    pub fn configure_cargo(&self, cmd: &mut std::process::Command) {
        match self {
            // Cargo uses the current directory's workspace by default.
            BuildWorkspace::Current => {}
            BuildWorkspace::ExternalHubris(workspace) => {
                cmd.arg("--manifest-path").arg(&workspace.manifest_path);
                cmd.arg("--locked");
                cmd.env("CARGO_TARGET_DIR", &workspace.target_dir);
            }
        }
    }
}

impl BuildConfig<'_> {
    /// Applies the arguments and environment to a given Command
    pub fn cmd(&self, subcommand: &str) -> std::process::Command {
        // NOTE: current_dir's docs suggest that you should use canonicalize
        // for portability. However, that's for when you're doing stuff like:
        //
        // Command::new("../cargo")
        //
        // That is, when you have a relative path to the binary being executed.
        // We are not including a path in the binary name, so everything is
        // peachy. If you change this line below, make sure to canonicalize
        // path.
        let mut cmd =
            std::process::Command::new(self.sysroot.join("bin").join("cargo"));

        cmd.arg(subcommand);
        self.workspace.configure_cargo(&mut cmd);
        cmd.arg("-p").arg(&self.crate_name);
        for a in &self.args {
            cmd.arg(a);
        }
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd
    }
}

////////////////////////////////////////////////////////////////////////////////

fn read_and_flatten_toml(
    cfg: &Path,
    hasher: &mut DefaultHasher,
    seen: &mut BTreeSet<PathBuf>,
) -> Result<toml_edit::DocumentMut> {
    use toml_patch::merge_toml_documents;

    // Prevent diamond inheritance
    if !seen.insert(cfg.to_owned()) {
        bail!(
            "{cfg:?} is inherited more than once; \
             diamond dependencies are not allowed"
        );
    }
    let cfg_contents = std::fs::read(cfg)
        .with_context(|| format!("could not read {}", cfg.display()))?;

    // Accumulate the contents into the buildhash here, so that we hash both
    // the inheritance file and the target (recursively, if necessary)
    hasher.write(&cfg_contents);

    let cfg_contents = std::str::from_utf8(&cfg_contents)
        .context("failed to read manifest as UTF-8")?;

    // Additive TOML file inheritance
    let mut doc = cfg_contents
        .parse::<toml_edit::DocumentMut>()
        .context("failed to parse TOML file")?;
    let Some(inherited_from) = doc.remove("inherit") else {
        // No further inheritance, so return the current document
        return Ok(doc);
    };

    use toml_edit::{Item, Value};
    let mut original = match inherited_from {
        // Single inheritance
        Item::Value(Value::String(s)) => {
            let file = cfg.parent().unwrap().join(s.value());
            read_and_flatten_toml(&file, hasher, seen)
                .with_context(|| format!("Could not load {file:?}"))?
        }
        // Multiple inheritance, applied sequentially
        Item::Value(Value::Array(a)) => {
            let mut doc: Option<toml_edit::DocumentMut> = None;
            for a in a.iter() {
                if let Value::String(s) = a {
                    let file = cfg.parent().unwrap().join(s.value());
                    let next: toml_edit::DocumentMut =
                        read_and_flatten_toml(&file, hasher, seen)
                            .with_context(|| {
                                format!("Could not load {file:?}")
                            })?;
                    match doc.as_mut() {
                        Some(doc) => merge_toml_documents(doc, next)?,
                        None => doc = Some(next),
                    }
                } else {
                    bail!("could not inherit from {a}; bad type");
                }
            }
            doc.ok_or_else(|| anyhow!("inherit array cannot be empty"))?
        }
        v => bail!("could not inherit from {v}; bad type"),
    };

    // Finally, apply any changes that are local in this file
    merge_toml_documents(&mut original, doc)?;
    Ok(original)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct BoardConfig {
    /// Info about how to interact with this board using probe-rs.
    pub probe_rs: Option<ProbeRsBoardConfig>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ProbeRsBoardConfig {
    /// The "chip name" used by probe-rs for flashing.
    pub chip_name: String,
}

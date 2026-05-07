//! Cgroup v2 taskgroup management for rt-app.
//!
//! Provides creation/removal of cgroup directories under the unified cgroup v2
//! hierarchy, enables the cpu controller on parents, writes cpu.weight and
//! cpu.max, and attaches processes through cgroup.procs.

use std::fs;
use std::io;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use log::{debug, error};
use nix::unistd::gettid;
use thiserror::Error;

/// Maximum number of taskgroups that can be allocated.
const MAX_TASKGROUPS: usize = 32;

/// Log prefix for taskgroup messages.
const PIN: &str = "[tg]";

#[derive(Debug, Error)]
pub enum TaskgroupError {
    #[error("{PIN} taskgroup limit exceeded (max {MAX_TASKGROUPS})")]
    LimitExceeded,

    #[error("{PIN} cgroup v2 mount point not found in /proc/mounts")]
    NoCgroup2Mount,

    #[error("{PIN} cgroup v2 cpu controller is not available at '{path}'")]
    NoCpuController { path: PathBuf },

    #[error("{PIN} cgroup operation failed for '{path}': {source}")]
    CgroupIo {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("{PIN} cannot attach process to taskgroup '{name}'")]
    AttachFailed { name: TaskgroupName },

    #[error("{PIN} invalid cgroup name '{0}'")]
    InvalidName(String),

    #[error("{PIN} invalid cpu.weight {0}; expected 1..=10000")]
    InvalidCpuWeight(u32),

    #[error("{PIN} invalid cpu.max '{0}'; expected 'max PERIOD' or 'QUOTA PERIOD'")]
    InvalidCpuMax(String),

    #[error("{PIN} conflicting cgroup v2 settings for taskgroup '{name}'")]
    ConflictingConfig { name: TaskgroupName },

    #[error("{PIN} controller not initialized")]
    NotInitialized,
}

pub type Result<T> = std::result::Result<T, TaskgroupError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuWeight(u32);

impl CpuWeight {
    pub fn new(value: u32) -> Result<Self> {
        if (1..=10_000).contains(&value) {
            Ok(Self(value))
        } else {
            Err(TaskgroupError::InvalidCpuWeight(value))
        }
    }

    pub fn value(self) -> u32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CpuQuota {
    Max,
    Quota(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuMax {
    quota: CpuQuota,
    period: NonZeroU64,
}

impl FromStr for CpuMax {
    type Err = TaskgroupError;

    fn from_str(value: &str) -> Result<Self> {
        let mut fields = value.split_whitespace();
        let quota_str = fields
            .next()
            .ok_or_else(|| TaskgroupError::InvalidCpuMax(value.to_owned()))?;
        let period_str = fields
            .next()
            .ok_or_else(|| TaskgroupError::InvalidCpuMax(value.to_owned()))?;
        if fields.next().is_some() {
            return Err(TaskgroupError::InvalidCpuMax(value.to_owned()));
        }

        let quota = if quota_str == "max" {
            CpuQuota::Max
        } else {
            let quota = quota_str
                .parse::<u64>()
                .ok()
                .filter(|q| *q > 0)
                .ok_or_else(|| TaskgroupError::InvalidCpuMax(value.to_owned()))?;
            CpuQuota::Quota(quota)
        };
        let period = period_str
            .parse::<u64>()
            .ok()
            .and_then(NonZeroU64::new)
            .ok_or_else(|| TaskgroupError::InvalidCpuMax(value.to_owned()))?;

        Ok(Self { quota, period })
    }
}

impl std::fmt::Display for CpuMax {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.quota {
            CpuQuota::Max => write!(f, "max {}", self.period),
            CpuQuota::Quota(quota) => write!(f, "{quota} {}", self.period),
        }
    }
}

/// A validated cgroup path name (e.g. "/mygroup/sub").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskgroupName(String);

impl TaskgroupName {
    /// Create a new `TaskgroupName`, rejecting empty or root-only paths.
    pub fn new(name: impl Into<String>) -> Result<Self> {
        let s = name.into();
        let trimmed = s.trim_matches('/');
        if trimmed.is_empty() {
            return Err(TaskgroupError::InvalidName(s));
        }
        Ok(Self(format!("/{trimmed}")))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn relative_path(&self) -> &str {
        self.0.trim_start_matches('/')
    }

    /// Iterate over the cumulative path components.
    ///
    /// For "/a/b/c" yields "/a", "/a/b", "/a/b/c".
    fn cumulative_components(&self) -> Vec<String> {
        let trimmed = self.0.trim_start_matches('/');
        let mut result = Vec::new();
        let mut current = String::new();
        for part in trimmed.split('/') {
            current.push('/');
            current.push_str(part);
            result.push(current.clone());
        }
        result
    }
}

impl std::fmt::Display for TaskgroupName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CgroupV2CpuConfig {
    pub weight: Option<CpuWeight>,
    pub max: Option<CpuMax>,
}

impl CgroupV2CpuConfig {
    pub fn new(weight: Option<u32>, max: Option<&str>) -> Result<Self> {
        Ok(Self {
            weight: weight.map(CpuWeight::new).transpose()?,
            max: max.map(CpuMax::from_str).transpose()?,
        })
    }

    fn merge(&mut self, name: &TaskgroupName, other: Self) -> Result<()> {
        merge_field(name, &mut self.weight, other.weight)?;
        merge_field(name, &mut self.max, other.max)?;
        Ok(())
    }
}

fn merge_field<T: Copy + PartialEq>(
    name: &TaskgroupName,
    dst: &mut Option<T>,
    src: Option<T>,
) -> Result<()> {
    match (*dst, src) {
        (Some(existing), Some(new_value)) if existing != new_value => {
            Err(TaskgroupError::ConflictingConfig { name: name.clone() })
        }
        (None, Some(new_value)) => {
            *dst = Some(new_value);
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Per-taskgroup data: the name, cgroup v2 cpu settings, and cleanup offset.
#[derive(Debug, Clone)]
pub struct TaskgroupData {
    pub name: TaskgroupName,
    pub cpu: CgroupV2CpuConfig,
    /// Index into `name.cumulative_components()` of the first directory we
    /// actually created. `None` if all directories already existed.
    pub mkdir_offset: Option<usize>,
}

impl TaskgroupData {
    fn new(name: TaskgroupName, cpu: CgroupV2CpuConfig) -> Self {
        Self {
            name,
            cpu,
            mkdir_offset: None,
        }
    }
}

/// Central controller that manages the cgroup v2 mount point and taskgroups.
#[derive(Debug, Clone)]
pub struct TaskgroupController {
    mount_point: Option<PathBuf>,
    taskgroups: Vec<TaskgroupData>,
}

impl TaskgroupController {
    pub fn new() -> Self {
        Self {
            mount_point: None,
            taskgroups: Vec::new(),
        }
    }

    pub fn count(&self) -> usize {
        self.taskgroups.len()
    }

    /// Discover the cgroup v2 mount point and verify the cpu controller exists.
    pub fn initialize(&mut self) -> Result<()> {
        if self.taskgroups.is_empty() {
            return Ok(());
        }
        let mount_point = self.find_mount_point()?;
        self.check_cpu_controller_at(&mount_point)?;
        debug!(
            "{PIN} cgroup v2 mountpoint [{}] found",
            mount_point.display()
        );
        self.mount_point = Some(mount_point);
        Ok(())
    }

    pub fn alloc_taskgroup(&mut self, name: TaskgroupName) -> Result<&mut TaskgroupData> {
        self.alloc_taskgroup_with_config(name, None, None)
    }

    pub fn alloc_taskgroup_with_config(
        &mut self,
        name: TaskgroupName,
        cpu_weight: Option<u32>,
        cpu_max: Option<&str>,
    ) -> Result<&mut TaskgroupData> {
        if self.taskgroups.len() >= MAX_TASKGROUPS {
            return Err(TaskgroupError::LimitExceeded);
        }

        let cpu = CgroupV2CpuConfig::new(cpu_weight, cpu_max)?;
        if let Some(idx) = self.taskgroups.iter().position(|tg| tg.name == name) {
            self.taskgroups[idx].cpu.merge(&name, cpu)?;
            return Ok(&mut self.taskgroups[idx]);
        }

        self.taskgroups.push(TaskgroupData::new(name, cpu));
        debug!("{PIN} # taskgroups allocated [{}]", self.taskgroups.len());
        Ok(self.taskgroups.last_mut().unwrap())
    }

    pub fn find_taskgroup(&self, name: &TaskgroupName) -> Option<&TaskgroupData> {
        self.taskgroups.iter().find(|tg| tg.name == *name)
    }

    pub fn find_taskgroup_mut(&mut self, name: &TaskgroupName) -> Option<&mut TaskgroupData> {
        self.taskgroups.iter_mut().find(|tg| tg.name == *name)
    }

    /// Attach the calling process to the given taskgroup.
    pub fn set_thread_taskgroup(&self, tg: &TaskgroupData) -> Result<()> {
        self.attach_process(tg.name.as_str(), gettid().as_raw())
            .map_err(|_| TaskgroupError::AttachFailed {
                name: tg.name.clone(),
            })
    }

    /// Attach the calling process by taskgroup path. "/" moves it to root.
    pub fn set_thread_taskgroup_name(&self, name: &str) -> Result<()> {
        if name == "/" {
            return self.reset_thread_taskgroup();
        }
        let tg_name = TaskgroupName::new(name.to_owned())?;
        let tg = self
            .find_taskgroup(&tg_name)
            .ok_or(TaskgroupError::AttachFailed { name: tg_name })?;
        self.set_thread_taskgroup(tg)
    }

    /// Attach an arbitrary process ID to a taskgroup. This is primarily used by
    /// host-level tests so cargo itself is not moved between cgroups.
    pub fn set_process_taskgroup(&self, name: &str, pid: libc::pid_t) -> Result<()> {
        if name != "/" {
            let tg_name = TaskgroupName::new(name.to_owned())?;
            if self.find_taskgroup(&tg_name).is_none() {
                return Err(TaskgroupError::AttachFailed { name: tg_name });
            }
        }
        self.attach_process(name, pid)
    }

    /// Move the calling process back to the root cgroup.
    pub fn reset_thread_taskgroup(&self) -> Result<()> {
        if self.taskgroups.is_empty() {
            return Ok(());
        }
        self.attach_process("/", gettid().as_raw())
    }

    pub fn add_cgroups(&mut self) -> Result<()> {
        for i in 0..self.taskgroups.len() {
            let name = self.taskgroups[i].name.clone();
            let offset = self.cgroup_mkdir(&name)?;
            self.taskgroups[i].mkdir_offset = offset;
            self.configure_cgroup(&self.taskgroups[i])?;
            debug!("{PIN} cgroup [{name}] added");
        }
        Ok(())
    }

    pub fn remove_cgroups(&mut self) -> Result<()> {
        if self.mount_point.is_none() {
            return Ok(());
        }
        for i in (0..self.taskgroups.len()).rev() {
            let name = self.taskgroups[i].name.clone();
            let offset = self.taskgroups[i].mkdir_offset;
            self.cgroup_rmdir(&name, offset)?;
            debug!("{PIN} cgroup [{name}] removed");
        }
        Ok(())
    }

    fn mount_point(&self) -> Result<&Path> {
        self.mount_point
            .as_deref()
            .ok_or(TaskgroupError::NotInitialized)
    }

    fn find_mount_point(&self) -> Result<PathBuf> {
        let content = fs::read_to_string("/proc/mounts").map_err(|e| TaskgroupError::CgroupIo {
            path: PathBuf::from("/proc/mounts"),
            source: e,
        })?;
        find_cgroup2_mount_point_in(&content)
    }

    fn check_cpu_controller_at(&self, path: &Path) -> Result<()> {
        let controllers_path = path.join("cgroup.controllers");
        let content =
            fs::read_to_string(&controllers_path).map_err(|e| TaskgroupError::CgroupIo {
                path: controllers_path.clone(),
                source: e,
            })?;
        if content
            .split_whitespace()
            .any(|controller| controller == "cpu")
        {
            Ok(())
        } else {
            Err(TaskgroupError::NoCpuController {
                path: controllers_path,
            })
        }
    }

    fn cgroup_mkdir(&self, name: &TaskgroupName) -> Result<Option<usize>> {
        let mp = self.mount_point()?;
        let components = name.cumulative_components();
        let mut first_created: Option<usize> = None;
        let mut parent = mp.to_path_buf();

        for (idx, component) in components.iter().enumerate() {
            self.enable_cpu_controller(&parent)?;
            let full_path = mp.join(component.trim_start_matches('/'));
            match fs::create_dir(&full_path) {
                Ok(()) => {
                    if first_created.is_none() {
                        first_created = Some(idx);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    debug!("{PIN} cgroup [{component}] exists, continue ...");
                }
                Err(e) => {
                    error!("{PIN} cgroup [{component}] unhandled error ({e})");
                    return Err(TaskgroupError::CgroupIo {
                        path: full_path,
                        source: e,
                    });
                }
            }
            parent = full_path;
        }
        Ok(first_created)
    }

    fn enable_cpu_controller(&self, cgroup_path: &Path) -> Result<()> {
        let controllers_path = cgroup_path.join("cgroup.controllers");
        if !controllers_path.exists() {
            return Ok(());
        }

        let controllers =
            fs::read_to_string(&controllers_path).map_err(|e| TaskgroupError::CgroupIo {
                path: controllers_path.clone(),
                source: e,
            })?;
        if !controllers
            .split_whitespace()
            .any(|controller| controller == "cpu")
        {
            return Err(TaskgroupError::NoCpuController {
                path: controllers_path,
            });
        }

        let subtree_control_path = cgroup_path.join("cgroup.subtree_control");
        if !subtree_control_path.exists() {
            return Ok(());
        }
        let subtree = fs::read_to_string(&subtree_control_path).unwrap_or_default();
        if subtree
            .split_whitespace()
            .any(|controller| controller == "cpu")
        {
            return Ok(());
        }
        fs::write(&subtree_control_path, "+cpu").map_err(|e| TaskgroupError::CgroupIo {
            path: subtree_control_path,
            source: e,
        })
    }

    fn configure_cgroup(&self, tg: &TaskgroupData) -> Result<()> {
        let cgroup_path = self.mount_point()?.join(tg.name.relative_path());

        if let Some(weight) = tg.cpu.weight {
            let path = cgroup_path.join("cpu.weight");
            fs::write(&path, weight.value().to_string())
                .map_err(|e| TaskgroupError::CgroupIo { path, source: e })?;
        }

        if let Some(max) = tg.cpu.max {
            let path = cgroup_path.join("cpu.max");
            fs::write(&path, max.to_string())
                .map_err(|e| TaskgroupError::CgroupIo { path, source: e })?;
        }

        Ok(())
    }

    fn cgroup_rmdir(&self, name: &TaskgroupName, offset: Option<usize>) -> Result<()> {
        let offset = match offset {
            Some(o) => o,
            None => return Ok(()),
        };

        let mp = self.mount_point()?;
        let components = name.cumulative_components();

        for idx in (offset..components.len()).rev() {
            let full_path = mp.join(components[idx].trim_start_matches('/'));
            match fs::remove_dir(&full_path) {
                Ok(()) => {}
                Err(e) => {
                    let component = &components[idx];
                    match e.raw_os_error() {
                        Some(libc::ENOTEMPTY) => {
                            debug!("{PIN} cgroup [{component}] not empty, continue ...");
                        }
                        Some(libc::EBUSY) => {
                            debug!("{PIN} cgroup [{component}] is busy, continue ...");
                        }
                        Some(libc::ENOENT) => {
                            debug!("{PIN} cgroup [{component}] doesn't exist, continue ...");
                        }
                        _ => {
                            error!("{PIN} cgroup [{component}] unhandled error ({e})");
                            return Err(TaskgroupError::CgroupIo {
                                path: full_path,
                                source: e,
                            });
                        }
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    fn attach_process(&self, name: &str, pid: libc::pid_t) -> Result<()> {
        let mp = self.mount_point()?;
        let procs_path = if name == "/" {
            mp.join("cgroup.procs")
        } else {
            mp.join(name.trim_start_matches('/')).join("cgroup.procs")
        };

        fs::write(&procs_path, pid.to_string()).map_err(|e| TaskgroupError::CgroupIo {
            path: procs_path,
            source: e,
        })
    }
}

impl Default for TaskgroupController {
    fn default() -> Self {
        Self::new()
    }
}

/// Extract the cgroup v2 mount point from `/proc/mounts` content.
fn find_cgroup2_mount_point_in(content: &str) -> Result<PathBuf> {
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        let _device = fields.next();
        let mount_dir = match fields.next() {
            Some(d) => d,
            None => continue,
        };
        let fs_type = match fields.next() {
            Some(t) => t,
            None => continue,
        };
        if fs_type == "cgroup2" {
            return Ok(PathBuf::from(mount_dir));
        }
    }
    Err(TaskgroupError::NoCgroup2Mount)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taskgroup_name_normalises_slashes() {
        let name = TaskgroupName::new("mygroup/sub").unwrap();
        assert_eq!(name.as_str(), "/mygroup/sub");

        let name = TaskgroupName::new("/mygroup/sub/").unwrap();
        assert_eq!(name.as_str(), "/mygroup/sub");

        let name = TaskgroupName::new("///a///b///").unwrap();
        assert_eq!(name.as_str(), "/a///b");
    }

    #[test]
    fn taskgroup_name_rejects_empty_and_root() {
        assert!(TaskgroupName::new("").is_err());
        assert!(TaskgroupName::new("/").is_err());
        assert!(TaskgroupName::new("///").is_err());
    }

    #[test]
    fn cumulative_components() {
        let name = TaskgroupName::new("/a/b/c").unwrap();
        assert_eq!(name.cumulative_components(), vec!["/a", "/a/b", "/a/b/c"]);

        let name = TaskgroupName::new("single").unwrap();
        assert_eq!(name.cumulative_components(), vec!["/single"]);
    }

    #[test]
    fn cpu_weight_validates_v2_range() {
        assert_eq!(CpuWeight::new(1).unwrap().value(), 1);
        assert_eq!(CpuWeight::new(10_000).unwrap().value(), 10_000);
        assert!(CpuWeight::new(0).is_err());
        assert!(CpuWeight::new(10_001).is_err());
    }

    #[test]
    fn cpu_max_parses_v2_values() {
        assert_eq!(
            "max 100000".parse::<CpuMax>().unwrap().to_string(),
            "max 100000"
        );
        assert_eq!(
            "3000 10000".parse::<CpuMax>().unwrap().to_string(),
            "3000 10000"
        );
        assert!("0 10000".parse::<CpuMax>().is_err());
        assert!("3000 0".parse::<CpuMax>().is_err());
        assert!("3000".parse::<CpuMax>().is_err());
        assert!("3000 10000 extra".parse::<CpuMax>().is_err());
    }

    #[test]
    fn find_mount_point_cgroup_v2() {
        let content = "\
sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0
cgroup2 /sys/fs/cgroup cgroup2 rw,nosuid,nodev,noexec,relatime 0 0
";
        let mp = find_cgroup2_mount_point_in(content).unwrap();
        assert_eq!(mp, PathBuf::from("/sys/fs/cgroup"));
    }

    #[test]
    fn find_mount_point_rejects_cgroup_v1_cpu() {
        let content = "\
cgroup /sys/fs/cgroup/cpu,cpuacct cgroup rw,nosuid,nodev,noexec,relatime,cpu,cpuacct 0 0
";
        assert!(find_cgroup2_mount_point_in(content).is_err());
    }

    #[test]
    fn alloc_and_find_taskgroup() {
        let mut ctrl = TaskgroupController::new();
        let name = TaskgroupName::new("group_a").unwrap();
        ctrl.alloc_taskgroup(name.clone()).unwrap();
        assert_eq!(ctrl.count(), 1);

        let found = ctrl.find_taskgroup(&name);
        assert!(found.is_some());
        assert_eq!(found.unwrap().name, name);
    }

    #[test]
    fn alloc_merges_matching_v2_settings() {
        let mut ctrl = TaskgroupController::new();
        let name = TaskgroupName::new("group_a").unwrap();
        ctrl.alloc_taskgroup_with_config(name.clone(), Some(100), None)
            .unwrap();
        ctrl.alloc_taskgroup_with_config(name.clone(), Some(100), Some("max 100000"))
            .unwrap();

        let tg = ctrl.find_taskgroup(&name).unwrap();
        assert_eq!(tg.cpu.weight.unwrap().value(), 100);
        assert_eq!(tg.cpu.max.unwrap().to_string(), "max 100000");
    }

    #[test]
    fn alloc_rejects_conflicting_v2_settings() {
        let mut ctrl = TaskgroupController::new();
        let name = TaskgroupName::new("group_a").unwrap();
        ctrl.alloc_taskgroup_with_config(name.clone(), Some(100), None)
            .unwrap();
        assert!(ctrl
            .alloc_taskgroup_with_config(name, Some(200), None)
            .is_err());
    }

    #[test]
    fn alloc_respects_max_limit() {
        let mut ctrl = TaskgroupController::new();
        for i in 0..MAX_TASKGROUPS {
            let name = TaskgroupName::new(format!("group_{i}")).unwrap();
            ctrl.alloc_taskgroup(name).unwrap();
        }
        let name = TaskgroupName::new("overflow").unwrap();
        assert!(ctrl.alloc_taskgroup(name).is_err());
    }

    #[test]
    fn cgroup_mkdir_constructs_v2_paths_and_enables_cpu() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("cgroup.controllers"), "cpu memory").unwrap();
        fs::write(tmp.path().join("cgroup.subtree_control"), "").unwrap();

        let mut ctrl = TaskgroupController::new();
        ctrl.mount_point = Some(tmp.path().to_path_buf());

        let name = TaskgroupName::new("/rtapp/group1").unwrap();
        let offset = ctrl.cgroup_mkdir(&name).unwrap();

        assert!(tmp.path().join("rtapp").is_dir());
        assert!(tmp.path().join("rtapp/group1").is_dir());
        assert_eq!(offset, Some(0));
        assert_eq!(
            fs::read_to_string(tmp.path().join("cgroup.subtree_control")).unwrap(),
            "+cpu"
        );
    }

    #[test]
    fn configure_cgroup_writes_cpu_weight_and_max() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ctrl = TaskgroupController::new();
        ctrl.mount_point = Some(tmp.path().to_path_buf());

        let name = TaskgroupName::new("/rtapp/group1").unwrap();
        fs::create_dir_all(tmp.path().join("rtapp/group1")).unwrap();
        fs::write(tmp.path().join("rtapp/group1/cpu.weight"), "100").unwrap();
        fs::write(tmp.path().join("rtapp/group1/cpu.max"), "max 100000").unwrap();

        ctrl.alloc_taskgroup_with_config(name.clone(), Some(250), Some("3000 10000"))
            .unwrap();
        let tg = ctrl.find_taskgroup(&name).unwrap();
        ctrl.configure_cgroup(tg).unwrap();

        assert_eq!(
            fs::read_to_string(tmp.path().join("rtapp/group1/cpu.weight")).unwrap(),
            "250"
        );
        assert_eq!(
            fs::read_to_string(tmp.path().join("rtapp/group1/cpu.max")).unwrap(),
            "3000 10000"
        );
    }

    #[test]
    fn add_and_remove_cgroups_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ctrl = TaskgroupController::new();
        ctrl.mount_point = Some(tmp.path().to_path_buf());

        let name1 = TaskgroupName::new("/rtapp/a").unwrap();
        let name2 = TaskgroupName::new("/rtapp/b").unwrap();
        ctrl.alloc_taskgroup(name1).unwrap();
        ctrl.alloc_taskgroup(name2).unwrap();

        ctrl.add_cgroups().unwrap();
        assert!(tmp.path().join("rtapp/a").is_dir());
        assert!(tmp.path().join("rtapp/b").is_dir());

        ctrl.remove_cgroups().unwrap();
        assert!(!tmp.path().join("rtapp/a").exists());
        assert!(!tmp.path().join("rtapp/b").exists());
    }

    #[test]
    #[ignore = "requires root write access to /sys/fs/cgroup"]
    fn host_cgroup_v2_create_config_attach_process() {
        let mut ctrl = TaskgroupController::new();
        let name = TaskgroupName::new(format!("/rtapp-test-{}", std::process::id())).unwrap();
        ctrl.alloc_taskgroup_with_config(name.clone(), Some(250), Some("max 100000"))
            .unwrap();
        ctrl.initialize()
            .expect("cgroup v2 with cpu controller is required");
        ctrl.add_cgroups().unwrap();

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let result = ctrl.set_process_taskgroup(name.as_str(), child.id() as libc::pid_t);
        child.kill().ok();
        child.wait().ok();

        result.unwrap();
        let cgroup_path = ctrl.mount_point().unwrap().join(name.relative_path());
        assert_eq!(
            fs::read_to_string(cgroup_path.join("cpu.weight"))
                .unwrap()
                .trim(),
            "250"
        );
        assert_eq!(
            fs::read_to_string(cgroup_path.join("cpu.max"))
                .unwrap()
                .trim(),
            "max 100000"
        );

        ctrl.remove_cgroups().unwrap();
    }
}

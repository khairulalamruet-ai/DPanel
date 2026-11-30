//! The machine's processors, memory, file systems and disks (Server utilities: CPU, RAM, disk,
//! server information).
//!
//! Everything is read from `/proc` and `/sys` as the agent's own user, and the sizes of the file
//! systems with `statvfs`: no shell, no helper. The texts are parsed by small pure functions.

use builtpanel_node_protocol::{
    AgentError, BlockDevice, FileSystemUse, MemoryUse, Operation, Output, Processor, ServerHardware,
};

use super::sqlimport::failed;

/// Most file systems listed (a node with thousands of container mounts would list them all).
const MAX_FILESYSTEMS: usize = 200;
/// Most disks and partitions listed.
const MAX_DISKS: usize = 200;

fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// The processors of `/proc/cpuinfo` (one block per processor, `key : value` lines).
fn processors(cpuinfo: &str) -> Vec<Processor> {
    cpuinfo
        .split("\n\n")
        .filter_map(|block| {
            let field = |key: &str| {
                block.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    (k.trim() == key).then(|| v.trim().to_owned())
                })
            };
            let index = field("processor")?.parse::<u32>().ok()?;
            let khz = field("cpu MHz")
                .and_then(|v| v.parse::<f64>().ok())
                .map_or(0, mhz_to_khz);
            let cache_kib = field("cache size")
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
                .unwrap_or(0);
            Some(Processor {
                index,
                vendor: field("vendor_id").unwrap_or_default(),
                model: field("model name")
                    .or_else(|| field("Model"))
                    .unwrap_or_default(),
                khz,
                cache_kib,
            })
        })
        .collect()
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn mhz_to_khz(mhz: f64) -> u64 {
    (mhz * 1000.0).round().clamp(0.0, 1e12) as u64
}

fn meminfo(text: &str, key: &str) -> u64 {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_mul(1024)
}

/// Memory in the columns of `free` (procps): cache counts the reclaimable slab too, and `used` is
/// what is neither free nor buffers or cache.
fn memory(text: &str) -> MemoryUse {
    let total = meminfo(text, "MemTotal");
    let free = meminfo(text, "MemFree");
    let buff_cache =
        meminfo(text, "Buffers") + meminfo(text, "Cached") + meminfo(text, "SReclaimable");
    let swap_total = meminfo(text, "SwapTotal");
    MemoryUse {
        total,
        used: total.saturating_sub(free).saturating_sub(buff_cache),
        free,
        shared: meminfo(text, "Shmem"),
        buff_cache,
        available: meminfo(text, "MemAvailable"),
        swap_total,
        swap_used: swap_total.saturating_sub(meminfo(text, "SwapFree")),
    }
}

/// File system types that are not storage (`df` leaves them out too).
const PSEUDO: &[&str] = &[
    "proc",
    "sysfs",
    "cgroup",
    "cgroup2",
    "devpts",
    "mqueue",
    "securityfs",
    "debugfs",
    "tracefs",
    "pstore",
    "bpf",
    "configfs",
    "fusectl",
    "hugetlbfs",
    "autofs",
    "binfmt_misc",
    "nsfs",
    "overlay",
    "squashfs",
    "efivarfs",
    "rpc_pipefs",
    "fuse.lxcfs",
    "fuse.portal",
    "devtmpfs",
    "ramfs",
    "selinuxfs",
];

/// `(source, type, mount)` of every mount in `/proc/self/mounts` worth listing: no pseudo file
/// systems, none inside a container's or the container engine's folders, each mount point once (the
/// last mount wins, as it is the one that is seen).
fn mounts(text: &str) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let (Some(source), Some(mount), Some(fstype)) = (f.first(), f.get(1), f.get(2)) else {
            continue;
        };
        let mount = unescape(mount);
        if PSEUDO.contains(fstype)
            || mount.starts_with("/var/lib/docker/")
            || mount.starts_with("/var/lib/containers/")
            || mount.contains("/.local/share/containers/")
            || mount.contains("/.local/share/docker/")
            || mount.starts_with("/run/docker/")
            || mount.starts_with("/run/containerd/")
            || mount.starts_with("/snap/")
        {
            continue;
        }
        out.retain(|(_, _, m)| *m != mount);
        out.push(((*source).to_owned(), (*fstype).to_owned(), mount));
    }
    out
}

/// `/proc/self/mounts` writes a space as `\040` (and a tab, a newline and `\` likewise).
fn unescape(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

fn filesystems(mount_text: &str) -> Vec<FileSystemUse> {
    mounts(mount_text)
        .into_iter()
        .filter_map(|(source, fstype, mount)| {
            let s = rustix::fs::statvfs(mount.as_str()).ok()?;
            if s.f_blocks == 0 {
                return None;
            }
            let unit = s.f_frsize;
            Some(FileSystemUse {
                source,
                fstype,
                size: s.f_blocks.saturating_mul(unit),
                used: s.f_blocks.saturating_sub(s.f_bfree).saturating_mul(unit),
                available: s.f_bavail.saturating_mul(unit),
                inodes_total: s.f_files,
                inodes_used: s.f_files.saturating_sub(s.f_ffree),
                mount,
            })
        })
        .take(MAX_FILESYSTEMS)
        .collect()
}

/// Whether a block device is worth listing (not a loop, RAM or device-mapper helper).
fn listed(name: &str) -> bool {
    !(name.starts_with("loop")
        || name.starts_with("ram")
        || name.starts_with("zram")
        || name.starts_with("nbd"))
}

/// Disks, their partitions and optical drives from `/sys/block`.
fn disks() -> Vec<BlockDevice> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/block") else {
        return out;
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| listed(n))
        .collect();
    names.sort();
    for name in names {
        let base = format!("/sys/block/{name}");
        let sectors = |path: &str| read(path).trim().parse::<u64>().unwrap_or(0) * 512;
        out.push(BlockDevice {
            kind: if name.starts_with("sr") {
                "rom"
            } else {
                "disk"
            }
            .to_owned(),
            size: sectors(&format!("{base}/size")),
            model: read(&format!("{base}/device/model")).trim().to_owned(),
            parent: None,
            name: name.clone(),
        });
        let mut parts: Vec<String> = std::fs::read_dir(&base)
            .map(|d| {
                d.filter_map(Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|p| std::path::Path::new(&format!("{base}/{p}/partition")).exists())
                    .collect()
            })
            .unwrap_or_default();
        parts.sort();
        for part in parts {
            out.push(BlockDevice {
                kind: "part".to_owned(),
                size: sectors(&format!("{base}/{part}/size")),
                model: String::new(),
                parent: Some(name.clone()),
                name: part,
            });
        }
    }
    out.truncate(MAX_DISKS);
    out
}

/// What `uname -a` says, from `/proc/sys/kernel` (system, name, release, version) and the machine
/// this agent was built for.
fn uname() -> String {
    let k = |name: &str| read(&format!("/proc/sys/kernel/{name}")).trim().to_owned();
    let machine = std::env::consts::ARCH;
    format!(
        "{} {} {} {} {machine} GNU/Linux",
        k("ostype"),
        k("hostname"),
        k("osrelease"),
        k("version"),
    )
}

/// The fastest a processor may run, in kHz: `cpufreq` when the system has it, otherwise the fastest
/// speed seen now.
fn max_khz(processors: &[Processor]) -> u64 {
    read("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq")
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|k| *k > 0)
        .unwrap_or_else(|| processors.iter().map(|p| p.khz).max().unwrap_or(0))
}

fn take() -> ServerHardware {
    let processors = processors(&read("/proc/cpuinfo"));
    ServerHardware {
        uname: uname(),
        max_khz: max_khz(&processors),
        processors,
        memory: memory(&read("/proc/meminfo")),
        filesystems: filesystems(&read("/proc/self/mounts")),
        disks: disks(),
    }
}

/// `report_server_hardware`.
///
/// # Errors
/// [`AgentError`]: only when the reading is cancelled.
pub async fn report_server_hardware(op: Operation) -> Result<Output, AgentError> {
    let Operation::ReportServerHardware = op else {
        return Err(super::wrong_operation());
    };
    let hardware = tokio::task::spawn_blocking(take)
        .await
        .map_err(|_| failed("the reading was cancelled").retryable())?;
    Ok(Output::ServerHardware {
        hardware: Box::new(hardware),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn processors_are_read_block_by_block() {
        let text = "processor\t: 0\nvendor_id\t: AuthenticAMD\nmodel name\t: AMD EPYC Processor\n\
                    cpu MHz\t\t: 2645.030\ncache size\t: 512 KB\n\n\
                    processor\t: 1\nvendor_id\t: AuthenticAMD\nmodel name\t: AMD EPYC Processor\n\
                    cpu MHz\t\t: 2645.030\ncache size\t: 512 KB\n";
        let p = processors(text);
        assert_eq!(p.len(), 2);
        assert_eq!(p[1].index, 1);
        assert_eq!(p[0].vendor, "AuthenticAMD");
        assert_eq!(p[0].model, "AMD EPYC Processor");
        assert_eq!(p[0].khz, 2_645_030);
        assert_eq!(p[0].cache_kib, 512);
        // An Arm machine names no model or cache.
        let arm = processors("processor\t: 0\nBogoMIPS\t: 50.00\nCPU part\t: 0xd0c\n");
        assert_eq!(arm.len(), 1);
        assert_eq!((arm[0].khz, arm[0].cache_kib), (0, 0));
    }

    #[test]
    fn memory_has_the_columns_of_free() {
        let text = "MemTotal:       16372548 kB\nMemFree:          730916 kB\nMemAvailable:    4398664 kB\n\
                    Buffers:          100000 kB\nCached:          4000000 kB\nSwapCached:  1 kB\n\
                    SwapTotal:       4194300 kB\nSwapFree:           3312 kB\nShmem:            284508 kB\n\
                    SReclaimable:     298664 kB\n";
        let m = memory(text);
        assert_eq!(m.total, 16_372_548 * 1024);
        assert_eq!(m.free, 730_916 * 1024);
        assert_eq!(m.buff_cache, 4_398_664 * 1024);
        assert_eq!(m.used, (16_372_548 - 730_916 - 4_398_664) * 1024);
        assert_eq!(m.shared, 284_508 * 1024);
        assert_eq!(m.swap_used, (4_194_300 - 3312) * 1024);
    }

    #[test]
    fn only_storage_mounts_are_listed_each_once() {
        let text = "/dev/sda2 / ext4 rw 0 0\nproc /proc proc rw 0 0\ntmpfs /run tmpfs rw 0 0\n\
                    overlay /var/lib/docker/overlay2/x/merged overlay rw 0 0\n\
                    tmpfs /run/user/1000 tmpfs rw 0 0\n/dev/loop3 /snap/core/1 squashfs ro 0 0\n\
                    shm /home/u/.local/share/containers/storage/x/shm tmpfs rw 0 0\n\
                    /dev/sdb1 /mnt/my\\040disk xfs rw 0 0\n/dev/sdc1 / ext4 rw 0 0\n";
        let m = mounts(text);
        let points: Vec<&str> = m.iter().map(|(_, _, p)| p.as_str()).collect();
        assert_eq!(points, ["/run", "/run/user/1000", "/mnt/my disk", "/"]);
        assert_eq!(m[3].0, "/dev/sdc1");
    }

    #[test]
    fn loop_and_ram_devices_are_left_out() {
        assert!(listed("sda") && listed("nvme0n1") && listed("sr0") && listed("vda"));
        assert!(!listed("loop0") && !listed("ram1") && !listed("zram0") && !listed("nbd3"));
    }

    #[test]
    fn this_machine_is_read() {
        let h = take();
        assert!(!h.processors.is_empty());
        assert!(h.memory.total > 0 && h.memory.available <= h.memory.total);
        assert!(h.uname.starts_with("Linux "), "{}", h.uname);
        assert!(h.filesystems.iter().all(|f| f.used <= f.size));
        eprintln!("{h:#?}");
    }
}

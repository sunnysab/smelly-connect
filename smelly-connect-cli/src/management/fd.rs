use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct OpenFdCounts {
    pub(super) socket: u64,
    pub(super) pipe: u64,
    pub(super) anon: u64,
    pub(super) other: u64,
}

/// 扫描 `/proc/self/fd`，按 readlink 目标分类。结果包含扫描期间持有的目录 fd 本身；
/// 扫描过程中已经关闭的 fd 会被跳过。
pub(super) fn scan_open_fds() -> io::Result<OpenFdCounts> {
    let mut counts = OpenFdCounts::default();
    for entry in fs::read_dir("/proc/self/fd")? {
        let Ok(target) = fs::read_link(entry?.path()) else {
            continue;
        };
        classify(&target, &mut counts);
    }
    Ok(counts)
}

fn classify(target: &Path, counts: &mut OpenFdCounts) {
    let target = target.as_os_str().as_bytes();
    if target.starts_with(b"socket:") {
        counts.socket += 1;
    } else if target.starts_with(b"pipe:") {
        counts.pipe += 1;
    } else if target.starts_with(b"anon_inode:") {
        counts.anon += 1;
    } else {
        counts.other += 1;
    }
}

//! Linux `/proc/mounts` parser for NFS / NFS4 detection without blocking on stale mounts.

use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    pub source: String,
    pub mount_point: String,
    pub fs_type: String,
}

/// Decodes octal escape sequences emitted by Linux `/proc/mounts`
/// (`\040` space, `\011` tab, `\012` newline, `\134` backslash).
pub fn decode_mount_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4].iter().all(|b| (b'0'..=b'7').contains(b))
        {
            let val = ((bytes[i + 1] - b'0') << 6)
                | ((bytes[i + 2] - b'0') << 3)
                | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_proc_mounts(content: &str) -> Vec<MountEntry> {
    content
        .lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let source = decode_mount_field(cols.next()?);
            let mount_point = decode_mount_field(cols.next()?);
            let fs_type = cols.next()?.to_owned();
            Some(MountEntry {
                source,
                mount_point,
                fs_type,
            })
        })
        .collect()
}

/// Finds the deepest mount point containing `path` using strict directory-boundary matching.
pub fn find_mount_for_path<'a>(mounts: &'a [MountEntry], path: &str) -> Option<&'a MountEntry> {
    let norm_path = path.trim_end_matches('/');
    let norm_path = if norm_path.is_empty() { "/" } else { norm_path };

    mounts
        .iter()
        .filter(|m| {
            let mp = m.mount_point.trim_end_matches('/');
            if mp.is_empty() {
                norm_path.starts_with('/')
            } else {
                norm_path == mp
                    || (norm_path.starts_with(mp)
                        && norm_path.as_bytes().get(mp.len()) == Some(&b'/'))
            }
        })
        .max_by_key(|m| m.mount_point.len())
}

pub fn is_nfs_mount(entry: &MountEntry) -> bool {
    matches!(entry.fs_type.as_str(), "nfs" | "nfs4")
}

/// Checks whether `path` resides on an NFS / NFS4 filesystem on Linux.
pub fn detect_nfs_on_linux(path: &Path) -> Option<MountEntry> {
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read_to_string("/proc/mounts").ok()?;
        let mounts = parse_proc_mounts(&raw);
        let entry = find_mount_for_path(&mounts, path.to_str()?)?;
        is_nfs_mount(entry).then(|| entry.clone())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_MOUNTS: &str = "\
/dev/nvme0n1p2 / ext4 rw,relatime 0 0
fileserver:/exports/lab /mnt/lab\\040data nfs4 rw,vers=4.2 0 0
fileserver:/exports/sub /mnt/lab\\040data/local ext4 rw 0 0
";

    #[test]
    fn decodes_spaces_and_respects_directory_boundaries() {
        let mounts = parse_proc_mounts(SAMPLE_MOUNTS);

        let inside = find_mount_for_path(&mounts, "/mnt/lab data/subject01").unwrap();
        assert!(is_nfs_mount(inside));
        assert_eq!(inside.mount_point, "/mnt/lab data");

        // False prefix must NOT match `/mnt/lab data`
        let sibling = find_mount_for_path(&mounts, "/mnt/lab data2/file").unwrap();
        assert_eq!(sibling.mount_point, "/");
        assert!(!is_nfs_mount(sibling));

        // Deeper non-NFS mount shadows parent NFS mount
        let nested = find_mount_for_path(&mounts, "/mnt/lab data/local/scratch").unwrap();
        assert_eq!(nested.fs_type, "ext4");
        assert!(!is_nfs_mount(nested));
    }
}

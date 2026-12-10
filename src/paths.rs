// Restrict names to a subset that resolves consistently across platforms.

use std::path::Path;

/// `FILE_ATTRIBUTE_REPARSE_POINT`: junctions, symlinks and mount points all carry it.
#[cfg_attr(
    not(windows),
    expect(dead_code, reason = "used by the Windows build; tested everywhere")
)]
const REPARSE_POINT: u32 = 0x400;

/// Whether file attributes mark a reparse point, which a scan must not walk through.
#[cfg_attr(
    not(windows),
    expect(dead_code, reason = "used by the Windows build; tested everywhere")
)]
pub(crate) const fn reparse_flag(attributes: u32) -> bool {
    attributes & REPARSE_POINT != 0
}

const RESERVED: [&str; 6] = ["con", "prn", "aux", "nul", "conin$", "conout$"];

fn reserved_device(segment: &str) -> bool {
    // `CON.txt` and `con .txt` are the device too: only the part before the first dot counts.
    let stem = segment
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let stem = stem.to_lowercase();
    if RESERVED.contains(&stem.as_str()) {
        return true;
    }
    // COM0..COM9, LPT0..LPT9 and their superscript forms.
    let letters: Vec<char> = stem.chars().collect();
    match letters.as_slice() {
        [a, b, c, last] => {
            matches!((a, b, c), ('c', 'o', 'm') | ('l', 'p', 't'))
                && (last.is_ascii_digit() || matches!(last, '¹' | '²' | '³'))
        }
        _ => false,
    }
}

/// Why a relative path is unsafe on Windows, or `None`. Backslash and slash both separate.
pub(crate) fn windows_violation(relative: &str) -> Option<&'static str> {
    if relative.starts_with(['/', '\\']) {
        return Some("rooted, UNC or device path");
    }
    if relative.contains(':') {
        return Some("drive letter or alternate data stream");
    }
    if relative
        .chars()
        .any(|c| c.is_control() || "<>\"|?*".contains(c))
    {
        return Some("character Windows does not allow in a name");
    }
    for segment in relative.split(['/', '\\']) {
        match segment {
            "." | "" => {}
            ".." => return Some("parent folder"),
            _ if segment.ends_with(['.', ' ']) => return Some("trailing dot or space"),
            _ if reserved_device(segment) => return Some("reserved device name"),
            _ => {}
        }
    }
    None
}

/// How path components compare inside a served folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaseSensitivity {
    Exact,
    Insensitive,
}

impl CaseSensitivity {
    /// Windows volumes fold letter case; Unix paths do not.
    pub(crate) const fn platform() -> Self {
        if cfg!(windows) {
            Self::Insensitive
        } else {
            Self::Exact
        }
    }
}

/// `path` is `root` or inside it.
pub(crate) fn contained(root: &Path, path: &Path, case: CaseSensitivity) -> bool {
    if case == CaseSensitivity::Exact {
        return path.starts_with(root);
    }
    let parts = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect()
    };
    parts(path).starts_with(&parts(root))
}

/// A stable 64-bit FNV-1a digest of the normalized folder path, as 16 hex digits. Windows has no
/// device and inode to cheaply read without `unsafe`, so a replaced folder is not detected there.
#[cfg_attr(
    not(windows),
    expect(dead_code, reason = "used by the Windows build; tested everywhere")
)]
pub(crate) fn path_digest(folder: &Path) -> String {
    let normal = folder.to_string_lossy().replace('\\', "/").to_lowercase();
    let normal = normal.trim_end_matches('/');
    let hash = normal
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("w-{hash:016x}")
}

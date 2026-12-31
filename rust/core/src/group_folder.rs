//! Names and paths of agent-group folders.
use anyhow::{Result, bail};
use std::path::{Component, Path, PathBuf};

fn is_reserved(folder: &str) -> bool {
    folder.to_lowercase() == "global"
}

/// ts: src/group-folder.ts#isValidGroupFolder
///
/// Aligned with the runtime label grammar: at most 63 bytes, alphanumeric at BOTH
/// ends. The folder rides sessions verbatim as the admission join label, so a folder
/// this admits but the label grammar refuses would create groups that can never
/// spawn. Narrower than the label grammar on charset (no dots), because folders
/// are also directory names.
pub fn is_valid_group_folder(folder: &str) -> bool {
    let bytes = folder.as_bytes();
    let ends = [bytes.first(), bytes.last()];
    folder.len() <= 63
        && ends.iter().all(|end| end.is_some_and(u8::is_ascii_alphanumeric))
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        && !is_reserved(folder)
}

/// ts: src/group-folder.ts#assertValidGroupFolder
///
/// `base` is the folder before a clash suffix was added, so the error can say it was taken.
pub fn assert_valid_group_folder(folder: &str, base: &str) -> Result<()> {
    if is_valid_group_folder(folder) {
        return Ok(());
    }
    // A folder derived from a name can only fail on these two; naming them tells the caller what to change.
    let length = jsrt::string::len(folder);
    let why = if is_reserved(folder) {
        "reserved".into()
    } else if length > 63 {
        let taken = if folder == base { String::new() } else { format!(" (\"{base}\" is already taken)") };
        format!("too long: {length} characters, at most 63{taken}")
    } else {
        "at most 63 characters of [A-Za-z0-9_-], alphanumeric at both ends (the folder is carried verbatim as a runtime label)".to_string()
    };
    bail!("Invalid group folder \"{folder}\" — {why}")
}

/// ts: src/group-folder.ts#newGroupFolder
///
/// The folder for a new agent whose name normalizes to `base`: `base`, or the
/// first free `base-2`, `base-3`… Fails, saying why, when it can't be a group
/// folder. An invalid `base` is not deduped: "global" would otherwise become
/// global-2 only where a v1 migration left groups/global.
///
/// `claimed` says whether an agent group already has the folder.
pub fn new_group_folder(groups_dir: &Path, base: &str, claimed: impl Fn(&str) -> Result<bool>) -> Result<String> {
    let mut folder = base.to_string();
    if is_valid_group_folder(base) {
        // Disk-aware: a folder with no claiming row is deleted-group residue, and
        // adopting it would re-scope the old group's data under the new agent.
        let mut n = 2;
        while claimed(&folder)? || group_folder_exists_on_disk(groups_dir, &folder)? {
            folder = format!("{base}-{n}");
            n += 1;
        }
    }
    assert_valid_group_folder(&folder, base)?;
    Ok(folder)
}

/// `path` with `.` and `..` worked out from the text alone, as Node's `path.resolve` does.
pub fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

fn within(base: &Path, folder: &str) -> Result<PathBuf> {
    let base = lexical(base);
    let path = lexical(&base.join(folder));
    // A first name such as `..x` is refused too.
    let inside = path.strip_prefix(&base).is_ok_and(|rest| !rest.to_string_lossy().starts_with(".."));
    if !inside {
        bail!("Path escapes base directory: {}", path.display());
    }
    Ok(path)
}

/// ts: src/group-folder.ts#resolveGroupFolderPath
pub fn resolve_group_folder_path(groups_dir: &Path, folder: &str) -> Result<PathBuf> {
    assert_valid_group_folder(folder, folder)?;
    within(groups_dir, folder)
}

/// ts: src/group-folder.ts#groupFolderExistsOnDisk
///
/// True when `groups/<folder>` is present on disk in any form: directory, file, or
/// symlink (even a dangling one, which still occupies the name). Every creation path
/// writes the DB row before mkdir, so presence with no claiming row is exactly
/// deleted-group residue or an operator-placed dir.
///
/// Confinement only, on purpose: occupancy must be probed for names the current
/// grammar refuses too. A legacy folder minted before the grammar tightened still
/// occupies its name, and refusing to LOOK would let a create mint a new identity
/// over its data.
pub fn group_folder_exists_on_disk(groups_dir: &Path, folder: &str) -> Result<bool> {
    Ok(within(groups_dir, folder)?.symlink_metadata().is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/group-folder.ts#{newGroupFolder,groupFolderExistsOnDisk,resolveGroupFolderPath}
    #[test]
    fn new_folders_skip_claimed_and_left_over_names() {
        let groups = std::env::temp_dir().join(format!("nanoclaw-groups-{}", std::process::id()));
        std::fs::create_dir_all(groups.join("a-2")).unwrap();
        std::os::unix::fs::symlink("/nowhere", groups.join("a-3")).unwrap();
        let claimed = |folder: &str| Ok(folder == "a");
        assert_eq!(new_group_folder(&groups, "a", claimed).unwrap(), "a-4");
        assert_eq!(new_group_folder(&groups, "b", claimed).unwrap(), "b");
        assert!(new_group_folder(&groups, "Global", claimed).unwrap_err().to_string().ends_with("— reserved"));
        let long = "a".repeat(62);
        let error = new_group_folder(&groups, &long, |folder| Ok(folder == long)).unwrap_err().to_string();
        assert!(error.contains("too long: 64 characters"), "{error}");
        assert!(error.contains("is already taken"), "{error}");
        assert!(group_folder_exists_on_disk(&groups, "../x").unwrap_err().to_string().starts_with("Path escapes"));
        assert_eq!(resolve_group_folder_path(&groups, "b").unwrap(), groups.join("b"));
        std::fs::remove_dir_all(&groups).unwrap();
    }
}

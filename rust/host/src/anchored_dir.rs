//! File work in folders an agent can write to.
//!
//! An agent can swap any folder it owns for a link to somewhere else, between our check and our use.
//! So nothing here goes back to a path: each step opens one name inside a folder that is already
//! open, and never follows a link.
use anyhow::{Context, Result, bail};
use nanoclaw_core::attachments::is_safe_attachment_name;
use rustix::fs::{self, AtFlags, CWD, FileType, Mode, OFlags};
use rustix::io::Errno;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Deeper than any real tree, and shallow enough that one we did not make cannot use up our open files.
const MAX_DEPTH: usize = 64;

/// ts: src/anchored-dir.ts#AnchoredDir
pub struct AnchoredDir(OwnedFd);

impl AnchoredDir {
    /// Open `root`, then one folder after another inside it. `None` if one is missing and `create` is off.
    /// `root` itself is trusted, so it may be a link.
    pub fn open(root: &Path, segments: &[&str], create: bool) -> Result<Option<Self>> {
        if create {
            std::fs::create_dir_all(root)?;
        }
        let mut dir = match fs::openat(CWD, root, OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()) {
            Ok(fd) => Self(fd),
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("open {}", root.display())),
        };
        for segment in segments {
            let Some(next) = dir.open_dir(segment, create)? else { return Ok(None) };
            dir = next;
        }
        Ok(Some(dir))
    }

    pub fn open_dir(&self, name: &str, create: bool) -> Result<Option<Self>> {
        if create {
            match self.make_dir(name) {
                Err(error) if errno(&error) == Some(Errno::EXIST) => {}
                made => made?,
            }
        }
        self.open_raw(OsStr::new(checked(name)?))
    }

    /// Fails if the name is taken.
    fn make_dir(&self, name: &str) -> Result<()> {
        Ok(fs::mkdirat(&self.0, checked(name)?, Mode::from_raw_mode(0o777))?)
    }

    fn open_raw(&self, name: &OsStr) -> Result<Option<Self>> {
        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match fs::openat(&self.0, name, flags, Mode::empty()) {
            Ok(fd) => Ok(Some(Self(fd))),
            Err(Errno::NOENT) => Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR) => bail!("refusing '{}': not a real directory", name.display()),
            Err(error) => Err(error).with_context(|| format!("open '{}'", name.display())),
        }
    }

    /// The flags keep us from following a link, and from waiting on a pipe with no writer.
    fn open_file(&self, name: &str, flags: OFlags) -> Result<File> {
        let flags = flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = fs::openat(&self.0, checked(name)?, flags, Mode::from_raw_mode(0o666))?;
        if FileType::from_raw_mode(fs::fstat(&fd)?.st_mode) != FileType::RegularFile {
            bail!("refusing '{name}': not a regular file");
        }
        Ok(File::from(fd))
    }

    pub fn read(&self, name: &str) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        self.open_file(name, OFlags::RDONLY)?.read_to_end(&mut data)?;
        Ok(data)
    }

    /// Fails if the name is taken, even by a link that leads nowhere.
    pub fn write_new(&self, name: &str, data: &[u8]) -> Result<()> {
        Ok(self.open_file(name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)?.write_all(data)?)
    }

    pub fn append(&self, name: &str, data: &[u8]) -> Result<()> {
        Ok(self.open_file(name, OFlags::WRONLY | OFlags::APPEND | OFlags::CREATE)?.write_all(data)?)
    }

    /// Readers see the old content or the new, never half of either.
    pub fn replace(&self, name: &str, data: &[u8]) -> Result<()> {
        let temporary = format!("{name}.tmp-{}-{}", std::process::id(), jsrt::date::now());
        // Refused when the name is taken: that file is not ours to remove.
        let mut file = self.open_file(&temporary, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)?;
        (file.write_all(data).map_err(anyhow::Error::from))
            .and_then(|()| Ok(fs::renameat(&self.0, &temporary, &self.0, checked(name)?)?))
            .inspect_err(|_| drop(self.unlink(&temporary)))
    }

    /// Everything inside, by name. Names that are not text cannot be used with the rest of this type.
    pub fn entries(&self) -> Result<Vec<String>> {
        let mut names = self.raw_entries()?.iter().map(|name| name.to_string_lossy().into()).collect::<Vec<String>>();
        names.sort();
        Ok(names)
    }

    fn raw_entries(&self) -> Result<Vec<std::ffi::OsString>> {
        let mut names = Vec::new();
        for entry in fs::Dir::read_from(&self.0)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                names.push(OsStr::from_bytes(name).to_os_string());
            }
        }
        Ok(names)
    }

    /// What kind of thing has this name. A link is a link, wherever it leads.
    pub fn kind(&self, name: &str) -> Result<Option<FileType>> {
        self.raw_kind(OsStr::new(checked(name)?))
    }

    fn raw_kind(&self, name: &OsStr) -> Result<Option<FileType>> {
        match fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(FileType::from_raw_mode(stat.st_mode))),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.raw_entries()?.is_empty())
    }

    pub fn read_link(&self, name: &str) -> Result<PathBuf> {
        let target = fs::readlinkat(&self.0, checked(name)?, Vec::new())?;
        Ok(OsStr::from_bytes(target.as_bytes()).into())
    }

    pub fn symlink(&self, target: impl AsRef<Path>, name: &str) -> Result<()> {
        Ok(fs::symlinkat(target.as_ref(), &self.0, checked(name)?)?)
    }

    pub fn unlink(&self, name: &str) -> Result<()> {
        Ok(fs::unlinkat(&self.0, checked(name)?, AtFlags::empty())?)
    }

    pub fn rmdir(&self, name: &str) -> Result<()> {
        Ok(fs::unlinkat(&self.0, checked(name)?, AtFlags::REMOVEDIR)?)
    }

    /// Remove a file, link or whole folder. A link inside goes, but not what it leads to.
    /// Fine if there is nothing to remove.
    pub fn remove_all(&self, name: &str) -> Result<()> {
        self.remove_entry(OsStr::new(checked(name)?), 1)
    }

    fn remove_entry(&self, name: &OsStr, depth: usize) -> Result<()> {
        if depth > MAX_DEPTH {
            bail!("directory tree too deep to remove safely");
        }
        let flags = match self.raw_kind(name)? {
            None => return Ok(()),
            Some(FileType::Directory) => {
                let Some(dir) = self.open_raw(name)? else { return Ok(()) };
                for entry in dir.raw_entries()? {
                    dir.remove_entry(&entry, depth + 1)?;
                }
                AtFlags::REMOVEDIR
            }
            Some(_) => AtFlags::empty(),
        };
        match fs::unlinkat(&self.0, name, flags) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Copy one file of `source` here, piece by piece: its size is up to the agent. Fails if the name is taken.
    pub fn copy_new(&self, source: &AnchoredDir, name: &str) -> Result<()> {
        copy_file(source, self, name)
    }

    /// Copy these files (`name` or `folder/name`, any depth) into a new folder here.
    pub fn copy_files(&self, source: &AnchoredDir, name: &str, files: &[String]) -> Result<()> {
        self.make_dir(name)?;
        let dest = self.open_dir(name, false)?.with_context(|| format!("copy destination '{name}' disappeared"))?;
        let mut folders: Vec<(&str, Vec<String>)> = Vec::new();
        for file in files {
            match file.split_once('/') {
                None => copy_file(source, &dest, file)?,
                Some((folder, rest)) => match folders.iter_mut().find(|(known, _)| *known == folder) {
                    Some((_, inside)) => inside.push(rest.into()),
                    None => folders.push((folder, vec![rest.into()])),
                },
            }
        }
        for (folder, inside) in folders {
            let from =
                source.open_dir(folder, false)?.with_context(|| format!("copy source '{folder}' disappeared"))?;
            dest.copy_files(&from, folder, &inside)?;
        }
        Ok(())
    }

    /// Copy everything here into `dest`, links as links.
    pub fn copy_tree(&self, dest: &AnchoredDir) -> Result<()> {
        self.copy_tree_at(dest, 0)
    }

    fn copy_tree_at(&self, dest: &AnchoredDir, depth: usize) -> Result<()> {
        if depth > MAX_DEPTH {
            bail!("skill tree too deep to copy safely");
        }
        for name in self.entries()? {
            match self.kind(&name)? {
                Some(FileType::Symlink) => dest.symlink(self.read_link(&name)?, &name)?,
                Some(FileType::Directory) => {
                    if let (Some(from), Some(to)) = (self.open_dir(&name, false)?, dest.open_dir(&name, true)?) {
                        from.copy_tree_at(&to, depth + 1)?;
                    }
                }
                Some(FileType::RegularFile) => copy_file(self, dest, &name)?,
                _ => {}
            }
        }
        Ok(())
    }
}

/// ts: src/anchored-dir.ts#copyRegularFile
fn copy_file(source: &AnchoredDir, dest: &AnchoredDir, name: &str) -> Result<()> {
    let mut from = source.open_file(name, OFlags::RDONLY)?;
    let mut to = dest.open_file(name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)?;
    std::io::copy(&mut from, &mut to)?;
    Ok(to.set_permissions(from.metadata()?.permissions())?)
}

fn checked(name: &str) -> Result<&str> {
    if !is_safe_attachment_name(name) {
        bail!("refusing unsafe entry name {}", jsrt::json::quote(name));
    }
    Ok(name)
}

/// The system's own reason, if that is what went wrong.
pub fn errno(error: &anyhow::Error) -> Option<Errno> {
    error.downcast_ref::<Errno>().copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nanoclaw-anchored-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        std::fs::write(dir.join("outside/secret"), "keep").unwrap();
        dir
    }

    // verifies: src/anchored-dir.ts#AnchoredDir
    #[test]
    fn links_are_never_followed() {
        let root = scratch("links");
        symlink(root.join("outside"), root.join("inbox")).unwrap();
        assert!(AnchoredDir::open(&root, &["inbox"], true).err().unwrap().to_string().contains("not a real directory"));
        let dir = AnchoredDir::open(&root, &["box"], true).unwrap().unwrap();
        symlink(root.join("outside/secret"), root.join("box/link")).unwrap();
        assert!(dir.read("link").is_err());
        assert!(dir.append("link", b"x").is_err());
        assert_eq!(errno(&dir.write_new("link", b"x").unwrap_err()), Some(Errno::EXIST));
        dir.replace("link", b"new").unwrap();
        assert_eq!(dir.read("link").unwrap(), b"new");
        assert_eq!(std::fs::read(root.join("outside/secret")).unwrap(), b"keep");
        assert!(dir.read("../outside/secret").is_err());
        assert!(AnchoredDir::open(&root, &["absent"], false).unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    // verifies: src/anchored-dir.ts#{AnchoredDir,copyRegularFile}
    #[test]
    fn copies_and_removes_whole_trees() {
        let root = scratch("trees");
        let from = AnchoredDir::open(&root, &["from"], true).unwrap().unwrap();
        from.write_new("run.sh", b"#!").unwrap();
        std::fs::set_permissions(root.join("from/run.sh"), PermissionsExt::from_mode(0o755)).unwrap();
        from.open_dir("a", true).unwrap().unwrap().write_new("b", b"b").unwrap();
        symlink(root.join("outside"), root.join("from/a/out")).unwrap();
        let top = AnchoredDir::open(&root, &[], false).unwrap().unwrap();
        top.copy_files(&from, "some", &["run.sh".into(), "a/b".into()]).unwrap();
        assert_eq!(std::fs::read(root.join("some/a/b")).unwrap(), b"b");
        assert_eq!(std::fs::metadata(root.join("some/run.sh")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(errno(&top.copy_files(&from, "some", &[]).unwrap_err()), Some(Errno::EXIST));
        let all = top.open_dir("all", true).unwrap().unwrap();
        from.copy_tree(&all).unwrap();
        assert_eq!(std::fs::read_link(root.join("all/a/out")).unwrap(), root.join("outside"));
        top.remove_all("all").unwrap();
        top.remove_all("all").unwrap();
        assert!(!root.join("all").exists() && root.join("outside/secret").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}

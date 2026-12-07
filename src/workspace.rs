use crate::{
    journal::Baseline,
    observer::{Dirty, Observer},
};
use anyhow::{Context, Result, bail, ensure};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, File, MetadataExt, OpenOptions, OpenOptionsExt, Permissions, PermissionsExt},
};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{self, Read, Write},
    os::{fd::BorrowedFd, unix::fs::MetadataExt as UnixMetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const STATE_DIR: &str = ".bento";
const MAX_STATE_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_IGNORES: &[&str] = &[
    ".git",
    ".bento",
    "bento.toml",
    ".env",
    ".env.*",
    ".ssh",
    ".aws",
    ".gnupg",
];

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct Snapshot {
    pub size: u64,
    pub hash: ContentId,
    pub executable: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ContentId(pub [u8; 32]);

impl Serialize for ContentId {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&hex::encode(self.0))
    }
}

impl<'de> Deserialize<'de> for ContentId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let value = std::borrow::Cow::<str>::deserialize(d)?;
        let mut bytes = [0; 32];
        hex::decode_to_slice(value.as_bytes(), &mut bytes).map_err(serde::de::Error::custom)?;
        Ok(Self(bytes))
    }
}

impl Snapshot {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.size <= i64::MAX as u64,
            "file size exceeds filesystem range"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Entry {
    File(Snapshot),
    Directory,
    Symlink(String),
    Unsupported,
}

impl Entry {
    pub(crate) fn validate(&self, path: &str) -> Result<()> {
        match self {
            Self::File(file) => file.validate(),
            Self::Directory => Ok(()),
            Self::Symlink(target) => {
                ensure!(
                    safe_link(path, target),
                    "unsafe relative symlink at {path:?}"
                );
                Ok(())
            }
            Self::Unsupported => bail!("unsupported filesystem entry at {path:?}"),
        }
    }
}

pub(crate) type Manifest = BTreeMap<String, Entry>;
pub(crate) type Patch = BTreeMap<String, Option<Entry>>;

pub(crate) fn apply_patch(tree: &mut Manifest, patch: Patch) -> BTreeSet<String> {
    patch
        .into_iter()
        .map(|(path, entry)| {
            if let Some(entry) = entry {
                tree.insert(path.clone(), entry);
            } else {
                tree.remove(&path);
            }
            path
        })
        .collect()
}

#[derive(Deserialize)]
struct LegacyBaseline {
    version: u8,
    peer: String,
    ignore: Vec<String>,
    files: BTreeMap<String, Snapshot>,
    #[serde(default)]
    pending: BTreeSet<String>,
}

type Fingerprint = (u64, u64, u64, u32, i64, i64, i64, i64);

pub(crate) struct Workspace {
    root: Dir,
    path: PathBuf,
    observer: Observer,
    case_sensitive: bool,
    last_verified: Option<Instant>,
    pub manifest: Manifest,
    state: Dir,
    pub id: String,
    ignores: GlobSet,
    cache: HashMap<String, (Fingerprint, Snapshot)>,
    _lock: std::fs::File,
}

impl Workspace {
    pub fn open(path: &Path, ignore: &[String]) -> Result<Self> {
        Self::open_beneath(path, None, ignore)
    }

    pub fn open_beneath(base: &Path, relative: Option<&str>, ignore: &[String]) -> Result<Self> {
        let ignores = compile_ignores(ignore)?;
        let mut path = base
            .canonicalize()
            .with_context(|| format!("resolve workspace {}", base.display()))?;
        let mut root = Dir::open_ambient_dir(&path, ambient_authority())
            .with_context(|| format!("open workspace {}", path.display()))?;
        if let Some(relative) = relative {
            ensure!(valid_path(relative), "invalid root path");
            for component in relative.split('/') {
                root = root
                    .open_dir_nofollow(component)
                    .with_context(|| format!("open authorized root {relative:?}"))?;
                path.push(component);
            }
        }
        let watcher_ignores = ignores.clone();
        let observer = Observer::watch(&path, move |relative| {
            relative
                .to_str()
                .is_none_or(|p| !ignored_tree(&watcher_ignores, p))
        })?;
        match root.create_dir(STATE_DIR) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let state = root.open_dir_nofollow(STATE_DIR)?;
        let lock = state
            .open_with(
                "lock",
                OpenOptions::new()
                    .write(true)
                    .create(true)
                    .follow(FollowSymlinks::No)
                    .mode(0o600),
            )?
            .into_std();
        lock.try_lock()
            .with_context(|| format!("lock workspace {}", path.display()))?;
        let identity = root.dir_metadata()?;
        let physical = format!("{}:{}", identity.dev(), identity.ino());
        let id = match read_state(&state, "replica")? {
            Some(mut file) => {
                let mut marker = String::new();
                (&mut file).take(128).read_to_string(&mut marker)?;
                match marker.split_once('\n') {
                    Some((id, previous)) if valid_id(id) && previous == physical => id.to_owned(),
                    Some((id, _)) if valid_id(id) => random_id()?,
                    None if valid_id(&marker) => marker,
                    _ => bail!("invalid workspace replica identity"),
                }
            }
            None => random_id()?,
        };
        let marker = format!("{id}\n{physical}");
        if read_state(&state, "replica")?
            .map(|file| {
                let mut contents = String::new();
                file.take(128)
                    .read_to_string(&mut contents)
                    .map(|_| contents)
            })
            .transpose()?
            .as_deref()
            != Some(&marker)
        {
            atomic_write(&state, "replica", |file| {
                Ok(file.write_all(marker.as_bytes())?)
            })?;
        }
        // Probe the destination filesystem instead of hard-coding a platform assumption.
        let case_probe = Stage::new(&state)?;
        let case_sensitive = match state.symlink_metadata(case_probe.name.to_ascii_uppercase()) {
            Ok(_) => false,
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(error) => return Err(error.into()),
        };
        drop(case_probe);
        let workspace = Self {
            root,
            path,
            observer,
            case_sensitive,
            last_verified: None,
            manifest: Manifest::new(),
            state,
            id,
            ignores,
            cache: HashMap::new(),
            _lock: lock,
        };
        workspace.recover_applications()?;
        Ok(workspace)
    }

    pub fn legacy_baseline(&self, peer: &str, ignore: &[String]) -> Result<Baseline> {
        let name = format!("peer-{peer}.json");
        let Some(file) = read_state(&self.state, &name)? else {
            return Ok(Baseline::default());
        };
        ensure!(
            file.metadata()?.len() <= MAX_STATE_BYTES,
            "legacy baseline too large"
        );
        let old: LegacyBaseline =
            serde_json::from_reader(io::BufReader::new(file.take(MAX_STATE_BYTES)))?;
        ensure!(
            old.version == 1 && old.peer == peer,
            "invalid legacy workspace baseline"
        );
        Ok(Baseline {
            files: if old.ignore == ignore {
                old.files
                    .into_iter()
                    .map(|(path, file)| (path, Entry::File(file)))
                    .collect()
            } else {
                BTreeMap::new()
            },
            pending: old
                .pending
                .into_iter()
                .filter(|path| self.check_path(path).is_ok())
                .collect(),
            retry: BTreeMap::new(),
        })
    }

    fn recover_applications(&self) -> Result<()> {
        for entry in self.state.entries()? {
            let name = entry?.file_name();
            if name.to_str().is_some_and(|name| name.starts_with("stage-")) {
                remove_entry(&self.state, &name)?;
                continue;
            }
            let Some(name) = name.to_str().filter(|p| p.starts_with("recovery-")) else {
                continue;
            };
            let Some(key) = name.strip_suffix(".json") else {
                if name.ends_with(".payload") {
                    continue;
                }
                bail!(
                    "unresolved saved entry at {}/.bento/{name}",
                    self.path.display()
                );
            };
            let mut data = Vec::new();
            open_regular(&self.state, name)?
                .take(16 * 1024)
                .read_to_end(&mut data)?;
            let record: Application = serde_json::from_slice(&data)?;
            self.check_path(&record.path)?;
            let payload = format!("{key}.payload");
            match entry_snapshot(&self.state, &payload, &record.path) {
                Ok(entry) if entry == record.before || Some(&entry) == record.after.as_ref() => {
                    remove_entry(&self.state, &payload)?;
                }
                Ok(_) => bail!(
                    "divergent displaced entry at {}/.bento/{payload} for {:?}",
                    self.path.display(),
                    record.path
                ),
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) => {}
                Err(error) => return Err(error),
            }
            self.state.remove_file(name)?;
            sync_dir(&self.state)?;
        }
        Ok(())
    }

    pub fn physical_path(&self) -> &Path {
        &self.path
    }

    pub fn generation(&self) -> Result<u64> {
        let Some(mut file) = read_state(&self.state, "generation")? else {
            return Ok(0);
        };
        let mut value = [0; 8];
        file.read_exact(&mut value)?;
        let mut extra = [0; 1];
        ensure!(file.read(&mut extra)? == 0, "invalid replica generation");
        Ok(u64::from_be_bytes(value))
    }

    pub fn advance(&self) -> Result<u64> {
        self.verify_root()?;
        let value = self
            .generation()?
            .checked_add(1)
            .context("replica generation exhausted")?;
        atomic_write(&self.state, "generation", |file| {
            Ok(file.write_all(&value.to_be_bytes())?)
        })?;
        Ok(value)
    }

    pub fn remember(&mut self, path: &str, entry: Option<Entry>) {
        let patch = BTreeMap::from([(path.to_owned(), entry)]);
        self.observer.update_directories(&patch);
        apply_patch(&mut self.manifest, patch);
    }

    pub fn event_fd(&self) -> BorrowedFd<'_> {
        self.observer.fd()
    }

    pub fn verification_interval(&self) -> Duration {
        self.observer.interval()
    }

    fn verify_root(&self) -> Result<()> {
        let opened = self.root.dir_metadata()?;
        let current = std::fs::symlink_metadata(&self.path)
            .with_context(|| format!("workspace root disappeared: {}", self.path.display()))?;
        ensure!(
            current.is_dir() && opened.dev() == current.dev() && opened.ino() == current.ino(),
            "workspace root was replaced: {}",
            self.path.display()
        );
        let opened = self.state.dir_metadata()?;
        let current = self.root.symlink_metadata(STATE_DIR)?;
        ensure!(
            current.is_dir() && opened.dev() == current.dev() && opened.ino() == current.ino(),
            "workspace metadata was replaced: {}",
            self.path.display()
        );
        let mut id = String::new();
        open_regular(&self.state, "replica")?
            .take(128)
            .read_to_string(&mut id)?;
        ensure!(
            id == format!(
                "{}\n{}:{}",
                self.id,
                self.root.dir_metadata()?.dev(),
                self.root.dir_metadata()?.ino()
            ),
            "workspace replica identity changed: {}",
            self.path.display()
        );
        Ok(())
    }

    pub fn refresh(&mut self, verify: bool) -> Result<Patch> {
        self.verify_root()?;
        let dirty = self.observer.take()?;
        if verify
            || self
                .last_verified
                .is_none_or(|t| t.elapsed() >= self.observer.interval())
            || matches!(dirty, Dirty::All)
        {
            let mut entries = Manifest::new();
            scan_dir(&self.root, "", &self.ignores, &mut self.cache, &mut entries)?;
            self.cache
                .retain(|path, _| matches!(entries.get(path), Some(Entry::File(_))));
            let mut patch = Patch::new();
            for (path, entry) in &entries {
                if self.manifest.get(path) != Some(entry) {
                    patch.insert(path.clone(), Some(entry.clone()));
                }
            }
            for path in self.manifest.keys() {
                if !entries.contains_key(path) {
                    patch.insert(path.clone(), None);
                }
            }
            self.observer.update_directories(&patch);
            self.manifest = entries;
            self.last_verified = Some(Instant::now());
            return Ok(patch);
        }
        let Dirty::Paths(paths) = dirty else {
            return Ok(Patch::new());
        };
        let mut candidates = BTreeSet::new();
        for path in paths {
            let path = path
                .to_str()
                .context("workspace contains a non-UTF-8 name")?;
            self.check_path(path)?;
            let topmost_unknown = path.match_indices('/').find_map(|(end, _)| {
                let parent = &path[..end];
                (!matches!(self.manifest.get(parent), Some(Entry::Directory))).then_some(parent)
            });
            let candidate = topmost_unknown.unwrap_or(path);
            if !candidate
                .match_indices('/')
                .any(|(end, _)| candidates.contains(&candidate[..end]))
            {
                candidates.insert(candidate.to_owned());
            }
        }

        let mut patch = Patch::new();
        for path in candidates {
            let old_subtree = format!("{path}/");
            let mut entries = Manifest::new();
            match self.parent(&path, false) {
                Ok((parent, name)) => match parent.symlink_metadata(&name) {
                    Ok(meta) => scan_entry(
                        &parent,
                        &name,
                        &path,
                        meta.file_type(),
                        &self.ignores,
                        &mut self.cache,
                        &mut entries,
                    )?,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                },
                Err(error)
                    if error.chain().any(|e| {
                        e.downcast_ref::<io::Error>().is_some_and(|io| {
                            matches!(
                                io.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                            )
                        })
                    }) => {}
                Err(error) => return Err(error),
            }

            if self.manifest.contains_key(&path) && !entries.contains_key(&path) {
                patch.insert(path.clone(), None);
                self.cache.remove(&path);
            }
            for (old, _) in self
                .manifest
                .range(old_subtree.clone()..)
                .take_while(|(p, _)| p.starts_with(&old_subtree))
            {
                if !entries.contains_key(old) {
                    patch.insert(old.clone(), None);
                    self.cache.remove(old);
                }
            }
            for (path, entry) in entries {
                if self.manifest.get(&path) != Some(&entry) {
                    patch.insert(path, Some(entry));
                }
            }
        }
        self.observer.update_directories(&patch);
        apply_patch(&mut self.manifest, patch.clone());
        Ok(patch)
    }

    pub fn check_path(&self, path: &str) -> Result<()> {
        ensure!(
            valid_path(path) && !ignored_tree(&self.ignores, path),
            "excluded or invalid path {path:?}"
        );
        Ok(())
    }

    fn parent(&self, path: &str, create: bool) -> Result<(Dir, String)> {
        self.check_path(path)?;
        let mut dir = self.root.try_clone()?;
        let (parents, name) = path.rsplit_once('/').unwrap_or(("", path));
        for part in parents.split('/').filter(|part| !part.is_empty()) {
            if create {
                match dir.create_dir(part) {
                    Ok(()) => sync_dir(&dir)?,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
            }
            let child = dir.open_dir_nofollow(part)?;
            if !self.case_sensitive && !has_open_spelling(&child, part) {
                ensure_exact_spelling(&dir, part)?;
            }
            dir = child;
        }
        Ok((dir, name.to_owned()))
    }

    pub fn open_file(&self, path: &str, expected: &Snapshot) -> Result<File> {
        let (dir, name) = self.parent(path, false)?;
        let file = open_regular(&dir, &name)?;
        if !self.case_sensitive && !has_open_spelling(&file, &name) {
            ensure_exact_spelling(&dir, &name)?;
        }
        let meta = file.metadata()?;
        ensure!(
            meta.len() == expected.size && executable(meta.mode()) == expected.executable,
            "source changed during sync: {path:?}"
        );
        // The receiving workspace verifies the streamed bytes against the scan.
        Ok(file)
    }

    pub fn put(
        &self,
        path: &str,
        incoming: &Snapshot,
        before: Option<&Entry>,
        body: &mut dyn Read,
    ) -> Result<()> {
        let mut stage = self.begin_incoming(path, incoming)?;
        stage.receive(incoming.size, body)?;
        self.finish_incoming(path, incoming, before, stage)
    }

    pub fn begin_incoming(&self, path: &str, incoming: &Snapshot) -> Result<Incoming> {
        self.check_path(path)?;
        incoming.validate()?;
        self.verify_root()?;
        Ok(Incoming {
            stage: Stage::new(&self.state)?,
            bytes: 0,
            digest: Sha256::new(),
            limit: incoming.size,
        })
    }

    pub fn finish_incoming(
        &self,
        path: &str,
        incoming: &Snapshot,
        before: Option<&Entry>,
        received: Incoming,
    ) -> Result<()> {
        self.verify_root()?;
        let actual = ContentId(received.digest.finalize().into());
        ensure!(
            received.bytes == incoming.size && actual == incoming.hash,
            "source changed during sync: {path:?}"
        );
        let staged = received.stage;
        staged
            .file
            .set_permissions(Permissions::from_mode(if incoming.executable {
                0o700
            } else {
                0o600
            }))?;
        staged.file.sync_all()?;
        let (dir, name) = self.parent(path, true)?;
        if let Some(before) = before {
            if !self.case_sensitive {
                ensure_exact_spelling(&dir, &name)?;
            }
            replace_existing(
                &self.state,
                &dir,
                &name,
                path,
                before,
                Some((&staged.name, Entry::File(incoming.clone()))),
            )
            .with_context(|| format!("replace {path:?}"))?;
        } else {
            // An initial copy must never replace an existing file or symlink.
            self.state
                .hard_link(&staged.name, &dir, &name)
                .with_context(|| format!("create {path:?} without overwriting"))?;
            sync_dir(&dir)?;
        }
        Ok(())
    }

    pub fn apply(&self, path: &str, before: Option<&Entry>, after: Option<&Entry>) -> Result<()> {
        self.verify_root()?;
        if let Some(entry) = before {
            entry.validate(path)?;
        }
        if let Some(entry) = after {
            entry.validate(path)?;
        }
        let (dir, name) = self.parent(path, after.is_some())?;
        let entry = match entry_snapshot(&dir, &name, path) {
            Ok(entry) => Some(entry),
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        if !self.case_sensitive && entry.is_some() {
            ensure_exact_spelling(&dir, &name)?;
        }
        if entry.as_ref() == after {
            return Ok(());
        }
        match (before, after) {
            (None, Some(Entry::Directory)) => dir.create_dir(&name)?,
            (Some(Entry::Directory), None) => {
                // Only remove empty directories. Excluded and concurrently created data
                // must survive even if the remote directory was removed.
                dir.remove_dir(&name)?;
            }
            (None, Some(Entry::Symlink(target))) => dir.symlink_contents(target, &name)?,
            (Some(before), Some(after @ (Entry::Directory | Entry::Symlink(_)))) => {
                let staged = format!("stage-{}", random_id()?);
                match after {
                    Entry::Directory => self.state.create_dir(&staged)?,
                    Entry::Symlink(target) => self.state.symlink_contents(target, &staged)?,
                    _ => unreachable!(),
                }
                let result = replace_existing(
                    &self.state,
                    &dir,
                    &name,
                    path,
                    before,
                    Some((&staged, after.clone())),
                );
                if self.state.symlink_metadata(&staged).is_ok() {
                    remove_entry(&self.state, &staged)?;
                }
                result?;
            }
            (Some(entry @ (Entry::File(_) | Entry::Symlink(_))), None) => {
                replace_existing(&self.state, &dir, &name, path, entry, None)?;
            }
            _ => bail!("cannot apply unsupported filesystem transition at {path:?}"),
        }
        sync_dir(&dir)
    }
}

#[derive(Deserialize, Serialize)]
struct Application {
    path: String,
    before: Entry,
    after: Option<Entry>,
}

fn replace_existing(
    state: &Dir,
    dir: &Dir,
    name: &str,
    path: &str,
    before: &Entry,
    replacement: Option<(&str, Entry)>,
) -> Result<()> {
    let record = Application {
        path: path.to_owned(),
        before: before.clone(),
        after: replacement.as_ref().map(|(_, entry)| entry.clone()),
    };
    ensure!(
        entry_snapshot(dir, name, path)? == *before,
        "destination changed during sync"
    );
    if matches!(before, Entry::Directory) {
        ensure!(
            dir.open_dir_nofollow(name)?.entries()?.next().is_none(),
            "directory still has contents at {path:?}"
        );
    }
    let key = format!("recovery-{}", random_id()?);
    let descriptor = format!("{key}.json");
    let payload = format!("{key}.payload");
    if let Some((staged, _)) = &replacement {
        state.rename(staged, state, &payload)?;
    }
    // Publishing the descriptor makes the adjacent payload name durable in the
    // same directory barrier. A crash before this point cannot have exchanged it.
    atomic_write(state, &descriptor, |file| {
        Ok(serde_json::to_writer(file, &record)?)
    })?;
    if replacement.is_some() {
        swap(state, &payload, dir, name)?;
    } else {
        dir.rename(name, state, &payload)?;
    }
    sync_dir(dir)?;
    sync_dir(state)?;

    let displaced = entry_snapshot(state, &payload, path)?;
    let unexpected_children = displaced == Entry::Directory
        && state
            .open_dir_nofollow(&payload)?
            .entries()?
            .next()
            .is_some();
    if displaced != *before || unexpected_children {
        if record.after.is_none() && state.hard_link(&payload, dir, name).is_ok() {
            sync_dir(dir)?;
            state.remove_file(&payload)?;
            state.remove_file(&descriptor)?;
            bail!("destination changed during deletion");
        }
        bail!("destination changed during installation; displaced entry saved at .bento/{payload}");
    }
    remove_entry(state, &payload)?;
    state.remove_file(&descriptor)?;
    sync_dir(state)
}

fn remove_entry(dir: &Dir, name: impl AsRef<Path>) -> Result<()> {
    if dir.symlink_metadata(name.as_ref())?.is_dir() {
        dir.remove_dir(name)?;
    } else {
        dir.remove_file(name)?;
    }
    Ok(())
}

fn swap(from: &Dir, source: &str, to: &Dir, destination: &str) -> Result<()> {
    use std::{ffi::CString, os::fd::AsRawFd};
    let source = CString::new(source)?;
    let destination = CString::new(destination)?;
    // Both names are single components and both file descriptors are confined.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from.as_raw_fd(),
            source.as_ptr(),
            to.as_raw_fd(),
            destination.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            from.as_raw_fd(),
            source.as_ptr(),
            to.as_raw_fd(),
            destination.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error()).context("atomically exchange workspace entries");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn has_open_spelling(file: &impl std::os::fd::AsRawFd, name: &str) -> bool {
    use std::{
        ffi::{CStr, OsStr},
        os::unix::ffi::OsStrExt,
    };
    let mut path = [0i8; libc::PATH_MAX as usize];
    // F_GETPATH writes at most PATH_MAX bytes to the supplied buffer.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) };
    if result != 0 {
        return false;
    }
    let bytes = unsafe { CStr::from_ptr(path.as_ptr()) }.to_bytes();
    Path::new(OsStr::from_bytes(bytes)).file_name() == Some(OsStr::new(name))
}

#[cfg(not(target_os = "macos"))]
fn has_open_spelling(_file: &impl std::os::fd::AsRawFd, _name: &str) -> bool {
    false
}

fn ensure_exact_spelling(dir: &Dir, name: &str) -> Result<()> {
    for entry in dir.entries()? {
        if entry?.file_name() == name {
            return Ok(());
        }
    }
    match dir.symlink_metadata(name) {
        Ok(_) => bail!("filesystem spelling collides with {name:?}"),
        Err(error) => Err(error.into()),
    }
}

fn entry_snapshot(dir: &Dir, name: &str, path: &str) -> Result<Entry> {
    let kind = dir.symlink_metadata(name)?.file_type();
    if kind.is_file() {
        Ok(Entry::File(snapshot(open_regular(dir, name)?)?))
    } else if kind.is_symlink() {
        link_entry(dir, name, path)
    } else if kind.is_dir() {
        Ok(Entry::Directory)
    } else {
        Ok(Entry::Unsupported)
    }
}

fn link_entry(dir: &Dir, name: &str, path: &str) -> Result<Entry> {
    let target = dir.read_link_contents(name)?;
    Ok(match target.to_str() {
        Some(target) if safe_link(path, target) => Entry::Symlink(target.to_owned()),
        _ => Entry::Unsupported,
    })
}

fn safe_link(path: &str, target: &str) -> bool {
    if target.is_empty()
        || target.starts_with('/')
        || target.contains(['\0', '\\'])
        || target.len() > 4096
    {
        return false;
    }
    let mut depth = path.bytes().filter(|byte| *byte == b'/').count();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." if depth == 0 => return false,
            ".." => depth -= 1,
            _ => depth += 1,
        }
    }
    true
}

fn scan_dir(
    dir: &Dir,
    prefix: &str,
    ignores: &GlobSet,
    cache: &mut HashMap<String, (Fingerprint, Snapshot)>,
    tree: &mut Manifest,
) -> Result<()> {
    for entry in dir.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .context("workspace contains a non-UTF-8 name")?;
        let path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        if ignored(ignores, &path) {
            continue;
        }
        ensure!(valid_path(&path), "unsupported path {path:?}");
        scan_entry(dir, name, &path, entry.file_type()?, ignores, cache, tree)?;
    }
    Ok(())
}

fn scan_entry(
    dir: &Dir,
    name: &str,
    path: &str,
    kind: cap_std::fs::FileType,
    ignores: &GlobSet,
    cache: &mut HashMap<String, (Fingerprint, Snapshot)>,
    tree: &mut Manifest,
) -> Result<()> {
    if kind.is_dir() {
        scan_dir(&dir.open_dir_nofollow(name)?, path, ignores, cache, tree)
            .with_context(|| format!("scan {path:?}"))?;
        tree.insert(path.to_owned(), Entry::Directory);
    } else if kind.is_file() {
        let file = open_regular(dir, name).with_context(|| format!("open {path:?}"))?;
        let key = fingerprint(&file)?;
        let value = match cache.get(path) {
            Some((old, snapshot)) if *old == key => snapshot.clone(),
            _ => {
                let value = snapshot(file).with_context(|| format!("scan {path:?}"))?;
                cache.insert(path.to_owned(), (key, value.clone()));
                value
            }
        };
        tree.insert(path.to_owned(), Entry::File(value));
    } else {
        tree.insert(
            path.to_owned(),
            if kind.is_symlink() {
                link_entry(dir, name, path)?
            } else {
                Entry::Unsupported
            },
        );
    }
    Ok(())
}

fn open_regular(dir: &Dir, name: &str) -> Result<File> {
    let file = dir.open_with(
        name,
        OpenOptions::new()
            .read(true)
            .follow(FollowSymlinks::No)
            .custom_flags(libc::O_NONBLOCK),
    )?;
    ensure!(
        file.metadata()?.is_file(),
        "expected a regular file at {name:?}"
    );
    Ok(file)
}

fn fingerprint(file: &File) -> Result<Fingerprint> {
    let m = file.metadata()?;
    Ok((
        m.dev(),
        m.ino(),
        m.len(),
        m.mode(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    ))
}

fn executable(mode: u32) -> bool {
    mode & 0o111 != 0
}

fn snapshot(mut file: File) -> Result<Snapshot> {
    let before = fingerprint(&file)?;
    let snapshot = hash_bytes(
        &mut (&mut file).take(before.2),
        &mut io::sink(),
        executable(before.3),
    )?;
    ensure!(
        snapshot.size == before.2 && fingerprint(&file)? == before,
        "file changed while being scanned"
    );
    Ok(snapshot)
}

fn hash_bytes(input: &mut dyn Read, output: &mut dyn Write, executable: bool) -> Result<Snapshot> {
    let mut hasher = Sha256::new();
    let mut size = 0;
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        output.write_all(&buffer[..n])?;
        size += n as u64;
    }
    Ok(Snapshot {
        size,
        hash: ContentId(hasher.finalize().into()),
        executable,
    })
}

pub(crate) fn valid_path(path: &str) -> bool {
    !path.contains(['\0', '\\'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && path.len() <= 4096
}

pub(crate) fn compile_ignores(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in DEFAULT_IGNORES
        .iter()
        .copied()
        .chain(patterns.iter().map(String::as_str))
    {
        let pattern = pattern.trim_end_matches('/');
        ensure!(
            !pattern.is_empty(),
            "ignore patterns must be relative globs"
        );
        builder.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .case_insensitive(true)
                .build()?,
        );
    }
    Ok(builder.build()?)
}

fn ignored(ignores: &GlobSet, path: &str) -> bool {
    ignores.is_match(path) || ignores.is_match(path.rsplit('/').next().unwrap_or(path))
}

fn ignored_tree(ignores: &GlobSet, path: &str) -> bool {
    ignored(ignores, path)
        || path
            .match_indices('/')
            .any(|(end, _)| ignored(ignores, &path[..end]))
}

fn read_state(dir: &Dir, name: &str) -> Result<Option<File>> {
    match dir.symlink_metadata(name) {
        Ok(_) => Ok(Some(open_regular(dir, name)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn random_id() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("generate workspace ID: {e}"))?;
    Ok(hex::encode(bytes))
}

pub(crate) struct Incoming {
    stage: Stage,
    limit: u64,
    pub bytes: u64,
    digest: Sha256,
}

impl Incoming {
    pub fn receive(&mut self, mut length: u64, reader: &mut dyn Read) -> Result<()> {
        ensure!(
            self.bytes
                .checked_add(length)
                .is_some_and(|end| end <= self.limit),
            "data exceeds staged file size"
        );
        let mut buffer = [0; 64 * 1024];
        while length > 0 {
            let size = length.min(buffer.len() as u64) as usize;
            reader.read_exact(&mut buffer[..size])?;
            self.stage.file.write_all(&buffer[..size])?;
            self.digest.update(&buffer[..size]);
            self.bytes += size as u64;
            length -= size as u64;
        }
        Ok(())
    }
}

struct Stage {
    dir: Dir,
    name: String,
    file: File,
}

impl Stage {
    fn new(dir: &Dir) -> Result<Self> {
        let name = format!("stage-{}", random_id()?);
        let file = dir.open_with(
            &name,
            OpenOptions::new().write(true).create_new(true).mode(0o600),
        )?;
        Ok(Self {
            dir: dir.try_clone()?,
            name,
            file,
        })
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = self.dir.remove_file(&self.name);
    }
}

fn atomic_write(dir: &Dir, name: &str, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let mut stage = Stage::new(dir)?;
    write(&mut stage.file)?;
    stage.file.sync_all()?;
    dir.rename(&stage.name, dir, name)?;
    sync_dir(dir)
}

fn sync_dir(dir: &Dir) -> Result<()> {
    dir.open(".")?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn installed_file_survives_recovery_before_old_entry_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("file"), b"before").unwrap();
        let workspace = Workspace::open(temp.path(), &[]).unwrap();
        let before = entry_snapshot(&workspace.root, "file", "file").unwrap();
        let stage = "recovery-fault.payload";
        workspace.state.write(stage, b"after").unwrap();
        let after = entry_snapshot(&workspace.state, stage, "file").unwrap();
        let record = Application {
            path: "file".into(),
            before,
            after: Some(after),
        };
        atomic_write(&workspace.state, "recovery-fault.json", |file| {
            Ok(serde_json::to_writer(file, &record)?)
        })
        .unwrap();
        swap(&workspace.state, stage, &workspace.root, "file").unwrap();
        drop(workspace);
        let workspace = Workspace::open(temp.path(), &[]).unwrap();
        assert_eq!(fs::read(temp.path().join("file")).unwrap(), b"after");
        assert!(!workspace.state.exists(stage));
        assert!(!workspace.state.exists("recovery-fault.json"));
    }

    #[test]
    fn copied_replica_marker_does_not_establish_continuity() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        let first = Workspace::open(old.path(), &[]).unwrap();
        fs::create_dir(new.path().join(STATE_DIR)).unwrap();
        fs::copy(
            old.path().join(".bento/replica"),
            new.path().join(".bento/replica"),
        )
        .unwrap();
        let replacement = Workspace::open(new.path(), &[]).unwrap();
        assert_ne!(first.id, replacement.id);
    }

    #[test]
    fn path_checks_reject_escapes() {
        let temp = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("outside"), b"private").unwrap();
        std::os::unix::fs::symlink(temp.path(), root.path().join("linked")).unwrap();
        assert!(Workspace::open_beneath(root.path(), Some("linked"), &[]).is_err());
        let workspace = Workspace::open(root.path(), &[]).unwrap();
        assert!(workspace.check_path("../outside").is_err());
        assert!(workspace.check_path("/outside").is_err());
        assert!(workspace.check_path(".bento/replica").is_err());
        assert!(
            workspace
                .apply("linked/outside", None, Some(&Entry::Directory))
                .is_err()
        );
        assert_eq!(fs::read(temp.path().join("outside")).unwrap(), b"private");
        assert!(!safe_link("x/link", "../../outside"));
    }
}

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
    path::Path,
};

const STATE_DIR: &str = ".bento";
const MAX_STATE_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_IGNORES: &[&str] = &[
    ".git",
    ".bento",
    "bento.toml",
    ".env",
    ".env.*",
    ".ssh",
    ".aws",
    ".gnupg",
];

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Snapshot {
    pub size: u64,
    hash: String,
    executable: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum Entry {
    File(Snapshot),
    Directory,
    Unsupported,
}

pub(crate) type Manifest = BTreeMap<String, Entry>;

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Baseline {
    version: u8,
    peer: String,
    ignore: Vec<String>,
    pub files: BTreeMap<String, Snapshot>,
    #[serde(default)]
    pub pending: BTreeSet<String>,
}

impl Baseline {
    pub fn record(&mut self, path: &str, file: Option<&Snapshot>) {
        self.pending.remove(path);
        match file {
            Some(file) => {
                self.files.insert(path.to_owned(), file.clone());
            }
            None => {
                self.files.remove(path);
            }
        }
    }
}

type Fingerprint = (u64, u64, u64, u32, i64, i64, i64, i64);

pub(crate) struct Workspace {
    root: Dir,
    state: Dir,
    pub id: String,
    ignores: GlobSet,
    cache: HashMap<String, (Fingerprint, Snapshot)>,
    _lock: std::fs::File,
}

impl Workspace {
    pub fn open(path: &Path, ignore: &[String]) -> Result<Self> {
        let ignores = compile_ignores(ignore)?;
        let root = Dir::open_ambient_dir(path, ambient_authority())
            .with_context(|| format!("open workspace {}", path.display()))?;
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
        for entry in state.entries()? {
            let name = entry?.file_name();
            ensure!(
                !name.to_string_lossy().starts_with("recovery-"),
                "found a saved file at {}/.bento/{}; recover it before syncing",
                path.display(),
                name.to_string_lossy()
            );
        }
        let id = match read_state(&state, "replica")? {
            Some(mut file) => {
                let mut id = String::new();
                (&mut file).take(33).read_to_string(&mut id)?;
                ensure!(valid_id(&id), "invalid workspace replica identity");
                id
            }
            None => {
                let id = random_id()?;
                atomic_write(&state, "replica", |file| Ok(file.write_all(id.as_bytes())?))?;
                id
            }
        };
        Ok(Self {
            root,
            state,
            id,
            ignores,
            cache: HashMap::new(),
            _lock: lock,
        })
    }

    pub fn load_baseline(&self, peer: &str, ignore: &[String]) -> Result<Baseline> {
        ensure!(valid_id(peer), "invalid peer replica identity");
        let name = format!("peer-{peer}.json");
        let mut pending = BTreeSet::new();
        if let Some(file) = read_state(&self.state, &name)? {
            ensure!(
                file.metadata()?.len() <= MAX_STATE_BYTES,
                "workspace baseline too large"
            );
            let baseline: Baseline =
                serde_json::from_reader(io::BufReader::new(file.take(MAX_STATE_BYTES)))?;
            ensure!(
                baseline.version == 1 && baseline.peer == peer,
                "invalid workspace baseline"
            );
            if baseline.ignore == ignore {
                return Ok(baseline);
            }
            pending = baseline
                .pending
                .into_iter()
                .filter(|path| !ignored_tree(&self.ignores, path))
                .collect();
        }
        Ok(Baseline {
            version: 1,
            peer: peer.to_owned(),
            ignore: ignore.to_vec(),
            files: BTreeMap::new(),
            pending,
        })
    }

    pub fn save_baseline(&self, baseline: &Baseline) -> Result<()> {
        let name = format!("peer-{}.json", baseline.peer);
        atomic_write(&self.state, &name, |file| {
            serde_json::to_writer(&mut *file, baseline)?;
            ensure!(
                file.metadata()?.len() <= MAX_STATE_BYTES,
                "workspace baseline too large"
            );
            Ok(())
        })
    }

    pub fn scan(&mut self) -> Result<Manifest> {
        let mut entries = Manifest::new();
        scan_dir(&self.root, "", &self.ignores, &mut self.cache, &mut entries)?;
        self.cache
            .retain(|path, _| matches!(entries.get(path), Some(Entry::File(_))));
        Ok(entries)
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
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
            }
            dir = dir.open_dir_nofollow(part)?;
        }
        Ok((dir, name.to_owned()))
    }

    pub fn open_file(&self, path: &str, expected: &Snapshot) -> Result<impl Read + use<>> {
        let (dir, name) = self.parent(path, false)?;
        let file = open_regular(&dir, &name)?;
        let meta = file.metadata()?;
        ensure!(
            meta.len() == expected.size && executable(meta.mode()) == expected.executable,
            "source changed during sync: {path:?}"
        );
        // The receiving workspace verifies the streamed bytes against the scan.
        Ok(file.take(expected.size))
    }

    pub fn put(
        &self,
        path: &str,
        incoming: &Snapshot,
        before: Option<&Snapshot>,
        body: &mut dyn Read,
    ) -> Result<()> {
        let (dir, name) = self.parent(path, true)?;
        let mut staged = Stage::new(&self.state)?;
        let actual = hash_bytes(
            &mut body.take(incoming.size),
            &mut staged.file,
            incoming.executable,
        )?;
        ensure!(actual == *incoming, "source changed during sync: {path:?}");
        staged
            .file
            .set_permissions(Permissions::from_mode(if incoming.executable {
                0o700
            } else {
                0o600
            }))?;
        staged.file.sync_all()?;

        if let Some(before) = before {
            replace_existing(&self.state, &dir, &name, before, Some(&staged.name))
                .with_context(|| format!("replace {path:?}"))?;
        } else {
            // An initial copy must never replace an existing file or symlink.
            self.state
                .hard_link(&staged.name, &dir, &name)
                .with_context(|| format!("create {path:?} without overwriting"))?;
        }
        Ok(())
    }

    pub fn delete(&self, path: &str, before: &Snapshot) -> Result<()> {
        let (dir, name) = self.parent(path, false)?;
        replace_existing(&self.state, &dir, &name, before, None)
            .with_context(|| format!("delete {path:?}"))
    }
}

fn replace_existing(
    state: &Dir,
    dir: &Dir,
    name: &str,
    before: &Snapshot,
    replacement: Option<&str>,
) -> Result<()> {
    ensure!(
        dir.symlink_metadata(name)?.is_file(),
        "destination type changed during sync"
    );
    // Claim the current directory entry before verifying it. A concurrent writer can
    // recreate the destination, in which case hard_link refuses to overwrite it.
    let backup = format!("recovery-{}", random_id()?);
    dir.rename(name, state, &backup)?;
    let result = (|| {
        ensure!(
            snapshot(open_regular(state, &backup)?)? == *before,
            "destination changed during sync"
        );
        if let Some(replacement) = replacement {
            state.hard_link(replacement, dir, name)?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        if state.hard_link(&backup, dir, name).is_err() {
            bail!("{error:#}; original entry saved at .bento/{backup}");
        }
        state.remove_file(&backup)?;
        return Err(error);
    }
    state.remove_file(&backup)?;
    Ok(())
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
        let kind = entry.file_type()?;
        if kind.is_dir() {
            scan_dir(&dir.open_dir_nofollow(name)?, &path, ignores, cache, tree)
                .with_context(|| format!("scan {path:?}"))?;
            tree.insert(path, Entry::Directory);
        } else if kind.is_file() {
            let file = open_regular(dir, name).with_context(|| format!("open {path:?}"))?;
            let key = fingerprint(&file)?;
            let value = match cache.get(&path) {
                Some((old, snapshot)) if *old == key => snapshot.clone(),
                _ => {
                    let value = snapshot(file).with_context(|| format!("scan {path:?}"))?;
                    cache.insert(path.clone(), (key, value.clone()));
                    value
                }
            };
            tree.insert(path, Entry::File(value));
        } else {
            tree.insert(path, Entry::Unsupported);
        }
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
        hash: hex::encode(hasher.finalize()),
        executable,
    })
}

pub(crate) fn valid_path(path: &str) -> bool {
    !path.contains(['\0', '\\'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && path.len() <= 4096
}

fn compile_ignores(patterns: &[String]) -> Result<GlobSet> {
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

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn random_id() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("generate workspace ID: {e}"))?;
    Ok(hex::encode(bytes))
}

struct Stage<'a> {
    dir: &'a Dir,
    name: String,
    file: File,
}

impl<'a> Stage<'a> {
    fn new(dir: &'a Dir) -> Result<Self> {
        let name = format!("stage-{}", random_id()?);
        let file = dir.open_with(
            &name,
            OpenOptions::new().write(true).create_new(true).mode(0o600),
        )?;
        Ok(Self { dir, name, file })
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        let _ = self.dir.remove_file(&self.name);
    }
}

fn atomic_write(dir: &Dir, name: &str, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let mut stage = Stage::new(dir)?;
    write(&mut stage.file)?;
    stage.file.sync_all()?;
    dir.rename(&stage.name, dir, name)?;
    Ok(())
}

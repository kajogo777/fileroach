use super::*;

#[derive(Serialize, Deserialize)]
struct Item {
    path: String,
    before: Option<Entry>,
    after: Option<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Plan {
    replica: String,
    created: u64,
    revision: String,
    items: Vec<Item>,
    done: usize,
}

fn parse_id(input: &str, prefix: char) -> Result<u64> {
    input
        .strip_prefix(prefix)
        .context("unexpected revision ID")?
        .parse()
        .context("invalid revision number")
}

fn resolve_time(input: &str) -> Result<u64> {
    if let Ok(t) = input.parse::<u64>() {
        return Ok(t);
    }
    let mut words = input.split_whitespace();
    let n = words.next().context("missing duration")?.parse::<u64>()?;
    let factor = match words.next().unwrap_or_default().trim_end_matches('s') {
        "second" => 1000,
        "minute" => 60000,
        "hour" => 3600000,
        "day" => DAY,
        _ => bail!("use Unix milliseconds or a duration like '10 minutes ago'"),
    };
    ensure!(
        words.next() == Some("ago") && words.next().is_none(),
        "expected a duration ending in ago"
    );
    now()
        .checked_sub(n.saturating_mul(factor))
        .context("time out of range")
}

impl History {
    pub(super) fn log(&self, scope: &str, after: Option<String>) -> Result<Value> {
        if scope != "." {
            self.workspace.check_path(scope)?;
        }
        let tx = self.archive().db.begin_read()?;
        let events = tx.open_table(EVENTS)?;
        let revisions = tx.open_table(TIMES)?;
        let mut changes = Vec::new();
        let mut next = None;
        let (sequence, boundary) = if let Some(token) = after.as_deref() {
            let (id, path) = token.split_once(':').context("invalid history cursor")?;
            (id.parse::<u64>()?, path)
        } else {
            (u64::MAX, "")
        };
        let mut cursor = String::new();
        for row in events.range(..(sequence, boundary))?.rev() {
            let (key, data) = row?;
            let (seq, path) = key.value();
            if !selected(path, scope) || self.workspace.check_path(path).is_err() {
                continue;
            }
            if changes.len() >= 64 {
                next = Some(cursor);
                break;
            }
            cursor = format!("{seq}:{path}");
            let e = event(path, data.value())?;
            let action = match (&e.before, &e.after) {
                (_, None) => "deleted",
                (None, _) => "created",
                _ => "modified",
            };
            let origin = match e.origin {
                1 => "peer",
                2 => "restore",
                0 => "local",
                _ => "observed",
            };
            let revision = revisions.get(seq)?.map(|_| format!("r{seq}"));
            changes.push(json!({"change":format!("c{seq}"),"path":path,"time_unix_ms":e.time,"origin":origin,"action":action,
                "before":e.before.as_ref().map(|_|format!("v{seq}")),"revision":revision}));
        }
        Ok(json!({"changes":changes,"next":next,"history":self.status()?}))
    }

    fn last_event(&self, scope: &str, deleted: bool) -> Result<(u64, Event)> {
        let tx = self.archive().db.begin_read()?;
        let index = tx.open_table(BY_PATH)?;
        for row in index.range((scope, 0)..=(scope, u64::MAX))?.rev() {
            let (k, v) = row?;
            let e = event(scope, v.value())?;
            if !deleted || e.after.is_none() {
                return Ok((k.value().1, e));
            }
        }
        bail!("no retained change for {scope:?}")
    }

    fn tree(&self, scope: &str, revision: u64) -> Result<Manifest> {
        let tx = self.archive().db.begin_read()?;
        ensure!(
            tx.open_table(TIMES)?.get(revision)?.is_some(),
            "unknown or expired tree revision"
        );
        let versions = tx.open_table(VERSIONS)?;
        let mut target = Manifest::new();
        let mut key = if scope == "." {
            String::new()
        } else {
            scope.into()
        };
        loop {
            let Some((k, _)) = versions.range((key.as_str(), 0)..)?.next().transpose()? else {
                break;
            };
            let path = k.value().0;
            if scope != "." && !selected(path, scope) && path > format!("{scope}/").as_str() {
                break;
            }
            if selected(path, scope)
                && let Some((_, data)) = versions
                    .range((path, 0)..=(path, revision))?
                    .next_back()
                    .transpose()?
                && !data.value().is_empty()
            {
                self.workspace.check_path(path)?;
                target.insert(path.into(), decode_entry(path, data.value())?);
            }
            key = format!("{path}\0");
        }
        Ok(target)
    }

    fn undo_items(&self, scope: &str, change: Option<String>) -> Result<(String, Vec<Item>)> {
        let tx = self.archive().db.begin_read()?;
        let events = tx.open_table(EVENTS)?;
        let seq = if let Some(id) = change {
            parse_id(&id, 'c')?
        } else if scope == "." {
            events.last()?.context("no changes")?.0.value().0
        } else {
            self.last_event(scope, false)?.0
        };
        let mut items = Vec::new();
        for row in
            events.range((seq, "")..(seq.checked_add(1).context("invalid change ID")?, ""))?
        {
            let (key, data) = row?;
            let path = key.value().1;
            if !selected(path, scope) {
                continue;
            }
            let e = event(path, data.value())?;
            ensure!(
                e.origin != 3 || e.before.is_some(),
                "initial observations have no known prior state"
            );
            ensure!(
                self.workspace.manifest.get(path) == e.after.as_ref(),
                "newer work at {path:?}; undo refused"
            );
            items.push(Item {
                path: path.to_owned(),
                before: e.after,
                after: e.before,
            });
        }
        ensure!(!items.is_empty(), "change unavailable");
        Ok((format!("c{seq}"), items))
    }

    fn resolve(
        &self,
        scope: &str,
        revision: Option<String>,
        at: Option<String>,
        deleted: bool,
    ) -> Result<(String, Manifest, bool)> {
        ensure!(
            usize::from(deleted) + usize::from(at.is_some()) + usize::from(revision.is_some()) == 1,
            "select one of --deleted, --at or --revision"
        );
        let tx = self.archive().db.begin_read()?;
        let times = tx.open_table(TIMES)?;
        let seq = if deleted {
            let (id, e) = self.last_event(scope, true)?;
            let before = e.before.context("previous entry unavailable")?;
            if before != Entry::Directory {
                return Ok((
                    format!("v{id}"),
                    Manifest::from([(scope.to_owned(), before)]),
                    true,
                ));
            }
            // A path can have older, unrelated deletions. Only use a complete
            // revision and changes belonging to the selected observation.
            let (previous, _) = times
                .range(..id)?
                .next_back()
                .transpose()?
                .context("no complete directory revision; inspect log")?;
            // A peer sends the children before the directory, potentially
            // across several checkpoint batches. An intervening revision
            // might already be missing half the tree. Never auto-apply it.
            if e.origin == 1 {
                let mut earliest = id;
                for row in tx.open_table(EVENTS)?.range(..(id, ""))?.rev() {
                    let (key, data) = row?;
                    let (seq, path) = key.value();
                    if !selected(path, scope) {
                        continue;
                    }
                    let child = event(path, data.value())?;
                    if child.origin != 1 || child.after.is_some() {
                        break;
                    }
                    earliest = seq;
                }
                if earliest <= previous.value() {
                    let (first, _) = times.range(..earliest)?.next_back().transpose()?.context(
                        "no complete pre-removal revision; inspect log for individual files",
                    )?;
                    bail!(
                        "directory removal crossed observations; inspect log and select --revision r{} or r{} explicitly",
                        first.value(),
                        previous.value()
                    );
                }
            }
            let mut tree = self.tree(scope, previous.value())?;
            ensure!(
                tree.get(scope) == Some(&Entry::Directory),
                "no complete directory revision; inspect log"
            );
            for row in tx.open_table(EVENTS)?.range((id, "")..(id + 1, ""))? {
                let (key, data) = row?;
                let path = key.value().1;
                if selected(path, scope) {
                    let child = event(path, data.value())?;
                    if let (Some(entry), None) = (child.before, child.after) {
                        self.workspace.check_path(path)?;
                        tree.insert(path.to_owned(), entry);
                    }
                }
            }
            return Ok((format!("v{id}"), tree, false));
        } else if let Some(at) = at {
            let target = resolve_time(&at)?;
            let mut found = None;
            let mut prev = 0;
            for row in times.iter()? {
                let (id, time) = row?;
                ensure!(time.value() >= prev, "clock changed; select a revision ID");
                prev = time.value();
                if prev <= target {
                    found = Some((id.value(), prev));
                }
            }
            let (id, time) = found.context("requested time predates available history")?;
            if let Some(gap) = tx.open_table(META)?.get("gap")? {
                ensure!(
                    gap.value() < time || gap.value() > target,
                    "capture gap; choose an exact revision"
                );
            }
            id
        } else {
            let revision = revision.unwrap();
            if revision.starts_with('v') {
                let id = parse_id(&revision, 'v')?;
                let path_versions = tx.open_table(BY_PATH)?;
                let data = path_versions
                    .get((scope, id))?
                    .context("path version unavailable")?;
                let entry = event(scope, data.value())?
                    .before
                    .context("no prior contents")?;
                ensure!(
                    entry != Entry::Directory,
                    "use a complete tree revision for directories"
                );
                return Ok((revision, Manifest::from([(scope.to_owned(), entry)]), true));
            }
            parse_id(&revision, 'r')?
        };
        Ok((format!("r{seq}"), self.tree(scope, seq)?, false))
    }

    pub(super) fn execute(&mut self, query: HistoryQuery) -> Result<Value> {
        let undo = matches!(query, HistoryQuery::Undo { .. });
        let (revision, mut items) = match query {
            HistoryQuery::Review { plan, offset } => {
                let stored = self.read_plan(&plan)?;
                return self.review(&plan, &stored, offset);
            }
            HistoryQuery::Apply { plan } => return self.apply_plan(&plan),
            HistoryQuery::Purge { path, apply } => return self.purge(&path, apply),
            HistoryQuery::Undo { path, change } => self.undo_items(&path, change)?,
            HistoryQuery::Restore {
                path,
                revision,
                at,
                deleted,
                to,
            } => {
                if path != "." {
                    self.workspace.check_path(&path)?;
                }
                let (label, mut target, single) = self.resolve(&path, revision, at, deleted)?;
                if let Some(dest) = to {
                    return self.export(&dest, &target);
                }
                ensure!(
                    !deleted || !self.workspace.manifest.contains_key(&path),
                    "destination recreated at {path:?}; export with --to"
                );
                let mut affected: BTreeSet<_> = target.keys().cloned().collect();
                if !single && !deleted {
                    affected.extend(
                        self.workspace
                            .manifest
                            .keys()
                            .filter(|p| selected(p, &path))
                            .cloned(),
                    );
                }
                let mut changes = Vec::new();
                for name in affected {
                    let before = self.workspace.manifest.get(&name).cloned();
                    let after = target.remove(&name);
                    if before == after {
                        continue;
                    }
                    ensure!(
                        !deleted || before.is_none(),
                        "destination recreated at {name:?}; export with --to"
                    );
                    changes.push(Item {
                        path: name,
                        before,
                        after,
                    });
                }
                (label, changes)
            }
            _ => bail!("invalid restore request"),
        };
        // Remove children before parents. Directories precede files on creation.
        items.sort_by(|a, b| match (a.after.is_none(), b.after.is_none()) {
            (true, true) => b.path.cmp(&a.path),
            (false, false) => a.path.cmp(&b.path),
            (true, false) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Greater,
        });
        if items.is_empty() {
            return Ok(json!({"applied":0,"revision":revision}));
        }
        for item in &items {
            self.workspace.check_path(&item.path)?;
            if let Some(entry) = &item.after {
                entry.validate(&item.path)?;
            }
        }
        let review = undo || items.iter().any(|i| i.before.is_some());
        let plan = Plan {
            replica: self.workspace.id.clone(),
            created: now(),
            revision,
            items,
            done: 0,
        };
        if !review && plan.items.len() == 1 {
            // Exclusive creation is its own retry boundary. Persist the guard
            // before publishing, without writing and rewriting a plan file.
            return self.apply(None, plan);
        }
        let id = format!("p{}", random_id()?);
        self.save_plan(&id, &plan)?;
        if review {
            return self.review(&id, &plan, 0);
        }
        self.apply_plan(&id)
    }

    fn review(&self, id: &str, plan: &Plan, offset: usize) -> Result<Value> {
        ensure!(offset < plan.items.len(), "invalid plan offset");
        let end = (offset + 64).min(plan.items.len());
        let changes = &plan.items[offset..end];
        for item in changes {
            self.workspace.check_path(&item.path)?;
        }
        Ok(
            json!({"plan":id,"revision":plan.revision,"count":plan.items.len(),"changes":changes,
            "next_offset":(end<plan.items.len()).then_some(end)}),
        )
    }

    fn save_plan(&self, id: &str, plan: &Plan) -> Result<()> {
        atomic_write(&self.archive().dir, &format!("plan-{id}"), |file| {
            Ok(serde_json::to_writer(file, plan)?)
        })
    }

    fn read_plan(&self, id: &str) -> Result<Plan> {
        ensure!(
            id.strip_prefix('p').is_some_and(valid_id),
            "invalid plan ID"
        );
        let name = format!("plan-{id}");
        let plan: Plan = serde_json::from_reader(io::BufReader::new(open_regular(
            &self.archive().dir,
            &name,
        )?))?;
        ensure!(
            plan.replica == self.workspace.id && now().saturating_sub(plan.created) < DAY,
            "expired plan"
        );
        ensure!(plan.done <= plan.items.len(), "invalid plan progress");
        Ok(plan)
    }

    fn apply_plan(&mut self, id: &str) -> Result<Value> {
        self.apply(Some(id), self.read_plan(id)?)
    }

    fn apply(&mut self, id: Option<&str>, mut plan: Plan) -> Result<Value> {
        if plan.done == plan.items.len() {
            return Ok(json!({"plan":id,"applied":plan.done,"durable":true}));
        }
        for item in &plan.items[plan.done..] {
            self.workspace.check_path(&item.path)?;
            let live = self.workspace.manifest.get(&item.path);
            ensure!(
                live == item.before.as_ref() || live == item.after.as_ref(),
                "plan stale at {:?}; preserve newer work",
                item.path
            );
            if let Some(Entry::File(file)) = &item.after {
                ensure!(self.archive().available(file)?, "missing historical object");
            }
        }
        let archive = self.archive();
        let tx = archive.db.begin_write()?;
        {
            let mut pending = archive.pending.lock().unwrap();
            for item in &plan.items[plan.done..] {
                let mut bytes = Vec::new();
                put_entry(&mut bytes, item.after.as_ref())?;
                tx.open_table(GUARDS)?
                    .insert(item.path.as_str(), bytes.as_slice())?;
                pending.guards.insert(item.path.clone(), item.after.clone());
            }
        }
        tx.commit()?;
        while plan.done < plan.items.len() {
            let item = &plan.items[plan.done];
            if self.workspace.manifest.get(&item.path) != item.after.as_ref() {
                self.install(&self.workspace, item)
                    .with_context(|| match id {
                        Some(id) => format!("resume {id}, completed {} entries", plan.done),
                        None => format!("restore {:?}", item.path),
                    })?;
            }
            crate::crash_at("history.after_restore_member");
            plan.done += 1;
            if let Some(id) = id
                && (plan.done.is_multiple_of(64) || plan.done == plan.items.len())
            {
                self.save_plan(id, &plan)?;
            }
        }
        if plan.items.len() == 1 && !matches!(plan.items[0].after, Some(Entry::Directory)) {
            let item = &plan.items[0];
            self.drain()?;
            self.workspace.remember(&item.path, item.after.clone())?;
            self.commit_patch(
                Patch::from([(item.path.clone(), item.after.clone())]),
                self.initialized,
            )?;
        } else {
            self.drain()?;
            let mut patch = Patch::new();
            for item in &plan.items {
                self.workspace.remember(&item.path, item.after.clone())?;
                patch.insert(item.path.clone(), item.after.clone());
            }
            self.commit_patch(patch, self.initialized)?;
        }
        Ok(json!({"plan":id,"applied":plan.done,"revision":plan.revision,"durable":true}))
    }

    fn install(&self, ws: &Workspace, item: &Item) -> Result<()> {
        let path = &item.path;
        let before = item.before.as_ref();
        if let Some(Entry::File(file)) = &item.after {
            if file.size <= INLINE {
                let tx = self.archive().db.begin_read()?;
                if let Some(value) = tx.open_table(SMALL)?.get(object_name(file).as_str())? {
                    return ws.put(path, file, before, &mut value.value());
                }
            }
            let source = open_regular(&self.archive().dir, &object_name(file))?;
            let mut incoming = ws.begin_incoming_with_space(path, file, 0)?;
            if clone_into(&source, &mut incoming.stage)? {
                incoming.stage.file.set_permissions(Permissions::from_mode(
                    if file.executable { 0o700 } else { 0o600 },
                ))?;
                incoming.stage.file.sync_all()?;
                let (parent, name) = ws.parent(path, true)?;
                let record = InstallMember {
                    index: 0,
                    application: Application {
                        path: path.clone(),
                        before: before.cloned(),
                        after: item.after.clone(),
                    },
                    receipt: None,
                };
                let installed =
                    ws.install_recorded(&parent, &name, record, Some(&incoming.stage.name))?;
                ws.cleanup_installs([installed])?;
            } else {
                ws.check_staging_budget(file.size, file.size)?;
                incoming.receive(file.size, &mut &source)?;
                ws.finish_incoming(path, file, before, incoming)?;
            }
        } else {
            let installed = ws.apply_recorded(path, before, item.after.as_ref(), None)?;
            ws.cleanup_installs(installed)?;
        }
        Ok(())
    }

    fn export(&self, dest: &Path, target: &Manifest) -> Result<Value> {
        ensure!(!target.is_empty(), "no entries to export");
        let parent = dest
            .parent()
            .context("missing export parent")?
            .canonicalize()?;
        ensure!(
            !parent.starts_with(&self.workspace.path),
            "choose a fresh directory outside the workspace"
        );
        let path = parent.join(dest.file_name().context("invalid export directory")?);
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        let root = Dir::open_ambient_dir(&path, ambient_authority())?;
        for (name, entry) in target {
            self.workspace.check_path(name)?;
            entry.validate(name)?;
            let (parents, leaf) = name.rsplit_once('/').unwrap_or(("", name));
            let mut dir = root.try_clone()?;
            for component in parents.split('/').filter(|s| !s.is_empty()) {
                match dir.create_dir(component) {
                    Ok(()) => sync_dir(&dir)?,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(error.into()),
                }
                dir = dir.open_dir_nofollow(component)?;
            }
            match entry {
                Entry::Directory => dir.create_dir(leaf)?,
                Entry::Symlink(target) => dir.symlink_contents(target, leaf)?,
                Entry::File(version) => {
                    let mut stage = Stage::new(&Arc::new(dir.try_clone()?))?;
                    let key = object_name(version);
                    let tx = self.archive().db.begin_read()?;
                    if let Some(bytes) = tx.open_table(SMALL)?.get(key.as_str())? {
                        stage.file.write_all(bytes.value())?;
                    } else {
                        let mut source = open_regular(&self.archive().dir, &key)?;
                        if !clone_into(&source, &mut stage)? {
                            io::copy(&mut source, &mut stage.file)?;
                        }
                    }
                    ensure!(
                        snapshot(open_regular(&dir, &stage.name)?)?.hash == version.hash,
                        "archive integrity failure"
                    );
                    stage
                        .file
                        .set_permissions(Permissions::from_mode(if version.executable {
                            0o700
                        } else {
                            0o600
                        }))?;
                    stage.file.sync_all()?;
                    rename_entry(&dir, &stage.name, &dir, leaf, false)?;
                    stage.cleanup = false;
                }
                Entry::Unsupported => bail!("unsupported export entry"),
            }
            sync_dir(&dir)?;
        }
        Ok(json!({"exported":target.len(),"destination":path}))
    }
}

//! Black-box comparison with a small independent replica model.

use std::{fs, path::Path, process::Command};

#[derive(Clone, Debug, Default)]
struct PathState {
    common: Option<String>,
    local: Option<String>,
    peer: Option<String>,
}

impl PathState {
    fn expect_round(&mut self) -> bool {
        if self.local == self.peer {
            self.common = self.local.clone();
        } else if self.local == self.common {
            self.local = self.peer.clone();
            self.common = self.peer.clone();
        } else if self.peer == self.common {
            self.peer = self.local.clone();
            self.common = self.local.clone();
        } else {
            return true;
        }
        false
    }
}

fn next(random: &mut u64) -> u64 {
    *random ^= *random << 13;
    *random ^= *random >> 7;
    *random ^= *random << 17;
    *random
}

fn mutate(random: &mut u64, base: &Path, name: &str, state: &mut Option<String>) {
    match next(random) % 7 {
        0 => {
            if state.take().is_some() {
                fs::remove_file(base.join(name)).unwrap();
            }
        }
        1 | 2 => {
            let value = next(random).to_string();
            fs::write(base.join(name), &value).unwrap();
            *state = Some(value);
        }
        _ => {}
    }
}

fn rename(random: &mut u64, root: &Path, model: &mut [PathState], local: bool) {
    let source = next(random) as usize % model.len();
    let destination = next(random) as usize % model.len();
    let value = |index: usize| {
        if local {
            &model[index].local
        } else {
            &model[index].peer
        }
    };
    if value(source).is_none() || value(destination).is_some() {
        return;
    }
    fs::rename(
        root.join(format!("file-{source}")),
        root.join(format!("file-{destination}")),
    )
    .unwrap();
    if local {
        model[destination].local = model[source].local.take();
    } else {
        model[destination].peer = model[source].peer.take();
    }
}

#[test]
fn randomized_offline_edits_match_the_model() {
    let temp = tempfile::tempdir().unwrap();
    let local = temp.path().join("local");
    let peer = temp.path().join("peer");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&peer).unwrap();
    let mut model = [const {
        PathState {
            common: None,
            local: None,
            peer: None,
        }
    }; 5];
    let mut random = 0x4821_a9ed;
    let binary = env!("CARGO_BIN_EXE_fileroach");
    let config = local.join("fileroach.toml");
    let endpoint = serde_json::to_string(&format!("local:{}", peer.display())).unwrap();
    fs::write(
        &config,
        format!("[roots.project]\nlocal = \".\"\nremote = \".\"\nremote_endpoint = {endpoint}\n"),
    )
    .unwrap();
    for round in 0..40 {
        for (index, file) in model.iter_mut().enumerate() {
            let name = format!("file-{index}");
            mutate(&mut random, &local, &name, &mut file.local);
            mutate(&mut random, &peer, &name, &mut file.peer);
        }
        rename(&mut random, &local, &mut model, true);
        rename(&mut random, &peer, &mut model, false);
        if round % 11 == 3 {
            continue;
        }
        let mut has_conflict = false;
        for file in &mut model {
            has_conflict |= file.expect_round();
        }
        let output = Command::new(binary)
            .arg("sync")
            .arg("--config")
            .arg(&config)
            .arg("--once")
            .env("FILEROACH_STATE_DIR", temp.path().join("statedir"))
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(if has_conflict { 2 } else { 0 }),
            "round {round}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        for (index, file) in model.iter().enumerate() {
            let name = format!("file-{index}");
            assert_eq!(
                fs::read_to_string(local.join(&name)).ok(),
                file.local,
                "local round {round}, {name}"
            );
            assert_eq!(
                fs::read_to_string(peer.join(&name)).ok(),
                file.peer,
                "peer round {round}, {name}"
            );
        }
    }
}

// SPDX-License-Identifier: AGPL-3.0-only

//! Exercise the selected store through the binary, including event side effects.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use cosmon_core::id::MoleculeId;
use cosmon_core::molecule::MoleculeStatus;
use cosmon_filestore::FileStore;
use cosmon_state::{Fleet, StateStore};

fn galaxy(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name).join(".cosmon");
    let formulas = dir.join("formulas");
    fs::create_dir_all(&formulas).unwrap();
    let config = format!(
        "[project]\nproject_id = 'fixture-{name}'\n[gates]\nbuild_command = 'echo gate-{name}'\n"
    );
    fs::write(dir.join("config.toml"), config).unwrap();
    fs::write(
        formulas.join("spark.formula.toml"),
        format!(
            r#"
formula = "spark"
version = 1
description = "State selection"
id_prefix = "from-{name}"
[vars.topic]
description = "Input"
required = true
[vars.nucleon_id]
description = "Author"
required = false
[[steps]]
id = "one"
title = "First"
description = "Start"
[[steps]]
id = "two"
title = "Second"
description = "Finish"
"#
        ),
    )
    .unwrap();
    let state = dir.join("state");
    FileStore::new(&state)
        .save_fleet(&Fleet::default())
        .unwrap();
    state
}

fn cs(dir: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cs"));
    cmd.current_dir(dir)
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("TMUX_TMPDIR", home)
        .env("NO_COLOR", "1")
        .arg("--json");
    cmd
}

fn ok(cmd: &mut Command) -> Output {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{cmd:?}: {out:?}");
    out
}

fn id(out: &Output) -> MoleculeId {
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    MoleculeId::new(json["id"].as_str().unwrap()).unwrap()
}

fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut result = BTreeMap::new();
    if dir.exists() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                result.extend(files(&path));
            } else {
                result.insert(path.clone(), fs::read(path).unwrap());
            }
        }
    }
    result
}

const BIRTH: &[&str] = &["nucleate", "spark", "--kind", "task", "--var", "topic=test"];

#[test]
fn lifecycle_and_event_readers_use_config_from_inside_and_outside() {
    for inside in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let a = galaxy(home, "alpha");
        let b = galaxy(home, "beta");
        let before = files(&b);
        let cwd = if inside {
            home.join("beta")
        } else {
            home.to_owned()
        };
        let run = |args: &[&str]| ok(cs(&cwd, home).arg("--config").arg(&a).args(args));
        let store = FileStore::new(&a);
        let task = id(&run(BIRTH));
        let briefing = fs::read_to_string(
            a.join("fleets/default/molecules")
                .join(task.as_str())
                .join("briefing.md"),
        )
        .unwrap();
        assert!(briefing.contains("gate-alpha") && !briefing.contains("gate-beta"));
        let project = store.load_molecule(&task).unwrap().project_id;
        assert_eq!(project.unwrap().as_str(), "fixture-alpha");
        let spark = id(&run(&["spark", "first"]));
        let drop_id = id(&run(&["drop", "second"]));
        for mol in [&task, &spark, &drop_id] {
            assert!(mol.as_str().starts_with("from-alpha-"));
            store.load_molecule(mol).unwrap();
        }
        // Avoid dispatching a worker just to exercise the running transition.
        let mut data = store.load_molecule(&task).unwrap();
        data.status = MoleculeStatus::Running;
        store.save_molecule(&task, &data).unwrap();
        let formula = home.join("alpha/.cosmon/formulas/spark.formula.toml");
        run(&[
            "evolve",
            task.as_str(),
            "--evidence",
            "tested",
            "--formula",
            formula.to_str().unwrap(),
        ]);
        assert_eq!(store.load_molecule(&task).unwrap().current_step, 1);
        run(&["complete", task.as_str(), "--ignore-mindguard"]);
        assert_eq!(
            store.load_molecule(&task).unwrap().status,
            MoleculeStatus::Completed
        );
        run(&["collapse", spark.as_str(), "--reason", "selection fixture"]);
        assert_eq!(
            store.load_molecule(&spark).unwrap().status,
            MoleculeStatus::Collapsed
        );
        for args in [&["events", "query"][..], &["errors"]] {
            assert!(String::from_utf8_lossy(&run(args).stdout).contains(spark.as_str()));
        }
        assert_eq!(files(&b), before);
        assert!(files(&home.join(".cosmon/state")).is_empty());
    }
}

#[test]
fn drop_selects_store_then_registry_then_config() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let a = galaxy(home, "alpha");
    let b = galaxy(home, "beta");
    let registry = home.join(".config/cosmon");
    fs::create_dir_all(&registry).unwrap();
    fs::write(
        registry.join("galaxies.toml"),
        format!(
            "[[galaxy]]\nname = 'alpha'\npath = '{}'\n",
            home.join("alpha").display()
        ),
    )
    .unwrap();
    let drop = |args: &[&str]| id(&ok(cs(home, home).args(args)));
    let path = a.to_str().unwrap();
    let other = b.to_str().unwrap();
    for mol in [
        drop(&["drop", "one", "--store-dir", path]),
        drop(&["--config", other, "drop", "two", "--galaxy", "alpha"]),
        drop(&[
            "--config",
            other,
            "drop",
            "three",
            "--galaxy",
            "missing",
            "--store-dir",
            path,
        ]),
    ] {
        assert!(mol.as_str().starts_with("from-alpha-"));
        let project = FileStore::new(&a).load_molecule(&mol).unwrap().project_id;
        assert_eq!(project.unwrap().as_str(), "fixture-alpha");
    }
    let before = files(&a);
    let out = cs(home, home)
        .arg("--config")
        .arg(&a)
        .args(["drop", "lost", "--galaxy", "missing"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown galaxy 'missing'"));
    assert_eq!(files(&a), before);
}

#[test]
fn global_fallback_remains_distinct_from_explicit_and_env() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let a = galaxy(home, "alpha");
    let c = galaxy(home, "gamma");
    galaxy(home, "beta");
    let formulas = home.join("alpha/.cosmon/formulas");
    let global = ok(cs(home, home)
        .args(BIRTH)
        .arg("--formulas-dir")
        .arg(&formulas));
    assert!(String::from_utf8_lossy(&global.stderr).contains("host-global fleet"));
    let refused = cs(home, home)
        .args(BIRTH)
        .arg("--require-galaxy")
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("refusing to nucleate"));
    let explicit = ok(cs(home, home)
        .args(BIRTH)
        .arg("--config")
        .arg(&a)
        .arg("--require-galaxy"));
    assert!(!String::from_utf8_lossy(&explicit.stderr).contains("host-global fleet"));
    let out = ok(cs(&home.join("beta"), home)
        .env("COSMON_STATE_DIR", &c)
        .arg("--config")
        .arg(&a)
        .args(BIRTH));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("COSMON_STATE_DIR"));
    FileStore::new(&a).load_molecule(&id(&out)).unwrap();
}

// Workers run with this variable set and no option: nothing may change for them.
#[test]
fn environment_state_alone_keeps_the_formulas_of_the_current_galaxy() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let c = galaxy(home, "gamma");
    galaxy(home, "beta");
    let out = ok(cs(&home.join("beta"), home)
        .env("COSMON_STATE_DIR", &c)
        .args(BIRTH));
    let mol = id(&out);
    assert!(mol.as_str().starts_with("from-beta-"));
    FileStore::new(&c).load_molecule(&mol).unwrap();
}

#[test]
fn formula_overrides_and_flat_stores_keep_their_precedence() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let a = galaxy(home, "alpha");
    galaxy(home, "beta");
    galaxy(home, "gamma");
    let cwd = home.join("beta");
    let mut cmd = cs(&cwd, home);
    cmd.env("COSMON_FORMULAS_DIR", home.join("gamma/.cosmon/formulas"))
        .arg("--config")
        .arg(&a)
        .args(BIRTH);
    assert!(id(&ok(&mut cmd)).as_str().starts_with("from-gamma-"));
    cmd.arg("--formulas-dir").arg(cwd.join(".cosmon/formulas"));
    assert!(id(&ok(&mut cmd)).as_str().starts_with("from-beta-"));
    let flat = ok(cs(&cwd, home)
        .args(BIRTH)
        .arg("--store-dir")
        .arg(home.join("flat")));
    assert!(id(&flat).as_str().starts_with("from-beta-"));
}

#[test]
fn explicit_config_file_and_ops_directory_take_priority() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let a = galaxy(home, "alpha");
    let b = galaxy(home, "beta");
    let out = ok(cs(home, home)
        .env("COSMON_CONFIG", home.join("beta/.cosmon/config.toml"))
        .arg("--config")
        .arg(&a)
        .args(BIRTH));
    let task = id(&out);
    let briefing = fs::read_to_string(
        a.join("fleets/default/molecules")
            .join(task.as_str())
            .join("briefing.md"),
    )
    .unwrap();
    assert!(briefing.contains("gate-beta") && !briefing.contains("gate-alpha"));
    let run = |args: &[&str]| {
        ok(cs(home, home)
            .arg("--config")
            .arg(&b)
            .args(args)
            .arg("--ops-dir")
            .arg(&a))
    };
    run(&["collapse", task.as_str(), "--reason", "override"]);
    assert_eq!(
        FileStore::new(&a).load_molecule(&task).unwrap().status,
        MoleculeStatus::Collapsed
    );
    for args in [&["events", "query"][..], &["errors"]] {
        assert!(String::from_utf8_lossy(&run(args).stdout).contains(task.as_str()));
    }
}

#[test]
fn only_deferred_commands_bypass_selection() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cmd");
    let call = regex::Regex::new(
        r"\b(resolve_state_dir(_with_origin)?|resolve_formulas_dir|default_state_dir)\s*\(",
    )
    .unwrap();
    let mut bypasses = BTreeSet::new();
    for (path, contents) in files(&root) {
        let relative = path.strip_prefix(&root).unwrap();
        if relative == Path::new("mod.rs")
            || !path.to_string_lossy().ends_with(".rs")
            || relative.starts_with("tests")
            || path.ends_with("tests.rs")
        {
            continue;
        }
        let source = String::from_utf8(contents).unwrap();
        let mut production = String::new();
        let mut test_module = false;
        for line in source.lines() {
            if line == "#[cfg(test)]" {
                test_module = true;
            } else if test_module {
                if line == "}" || (!line.starts_with(' ') && line.ends_with(';')) {
                    test_module = false;
                }
            } else if !line.trim_start().starts_with("//") {
                production.push_str(line);
                production.push('\n');
            }
        }
        if call.is_match(&production) {
            bypasses.insert(relative.to_owned());
        }
    }
    assert_eq!(
        bypasses,
        BTreeSet::from([PathBuf::from("guard.rs"), PathBuf::from("tackle.rs")])
    );
}

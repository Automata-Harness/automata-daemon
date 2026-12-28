// SPDX-License-Identifier: MIT OR Apache-2.0
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::items_after_statements
)]
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use automata_plugins::manager::artifact_tree_digest;
use automata_plugins::registry::{
    REGISTRY_SCHEMA, RegistryCompatibility, RegistryIndex, RegistryPackage, RegistryRevocations,
    RegistryVersion, version_signing_payload,
};
use automata_plugins::security::hex_encode;
use automata_plugins::{MANIFEST_VERSION, PluginManifest, RuntimePart, all_targets};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_automata")
}

struct Fixture {
    temp: automata_testkit::TempDir,
    workspace: PathBuf,
    index: PathBuf,
    trust: PathBuf,
    pair: Ed25519KeyPair,
    config: String,
}

fn write_artifact(root: &Path, name: &str, version: &str) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).expect("artifact");
    let manifest = PluginManifest {
        name: String::from("demo"),
        version: version.to_owned(),
        description: String::from("CLI registry fixture"),
        entry: String::from("probe"),
        capabilities: Vec::new(),
        digest: None,
        targets: all_targets(),
        manifest_version: MANIFEST_VERSION,
        runtime: Some(RuntimePart {
            capabilities: vec![String::from("tool:register")],
        }),
        ui: None,
        publisher: None,
        signature: None,
        env: Vec::new(),
        require_sandbox: false,
    };
    fs::write(
        dir.join("plugin.toml"),
        toml::to_string(&manifest).expect("manifest"),
    )
    .expect("manifest write");
    let probe = dir.join("probe");
    fs::write(&probe, format!("#!/bin/sh\necho demo {version}\n")).expect("probe");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&probe, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    dir
}

fn signed_version(
    package: &RegistryPackage,
    pair: &Ed25519KeyPair,
    version: &str,
    locator: &str,
    dir: &Path,
) -> RegistryVersion {
    let mut entry = RegistryVersion {
        version: version.to_owned(),
        digest: artifact_tree_digest(dir).expect("digest"),
        signature: "00".repeat(64),
        artifact: Some(locator.to_owned()),
        manifest_version: 2,
        schema_version: 1,
        yanked: false,
        revoked: None,
    };
    let payload = version_signing_payload(package, &entry).expect("payload");
    entry.signature = hex_encode(pair.sign(&payload).as_ref());
    entry
}

fn fixture() -> Fixture {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("key");
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("pair");
    let temp = automata_testkit::TempDir::new("cli-registry").expect("temp");
    let workspace = temp.path().join("workspace");
    fs::create_dir_all(workspace.join(".automata")).expect("workspace");
    let config = String::from("# operator config\n[extensions.plugins.demo]\nenabled = true\n");
    fs::write(workspace.join(".automata/config.toml"), &config).expect("config");
    let dir1 = write_artifact(temp.path(), "artifacts/demo-0.1.0", "0.1.0");
    let dir2 = write_artifact(temp.path(), "artifacts/demo-0.2.0", "0.2.0");
    let mut package = RegistryPackage {
        name: String::from("acme/demo"),
        publisher: String::from("acme"),
        description: String::from("CLI registry fixture"),
        docs: String::from("docs/demo.md"),
        screenshots: Vec::new(),
        capabilities: vec![String::from("tool:register")],
        compatibility: RegistryCompatibility {
            min_host_version: String::from("0.1.0"),
            max_host_version: Some(String::from("1.0.0")),
            manifest_versions: vec![2],
            schema_versions: vec![1],
        },
        versions: Vec::new(),
    };
    package.versions.push(signed_version(
        &package,
        &pair,
        "0.1.0",
        "artifacts/demo-0.1.0",
        &dir1,
    ));
    package.versions.push(signed_version(
        &package,
        &pair,
        "0.2.0",
        "artifacts/demo-0.2.0",
        &dir2,
    ));
    let index = temp.path().join("index.json");
    fs::write(
        &index,
        serde_json::to_string_pretty(&RegistryIndex {
            schema: REGISTRY_SCHEMA.to_owned(),
            packages: vec![package],
            revoked: RegistryRevocations::default(),
        })
        .expect("json"),
    )
    .expect("index");
    let trust = temp.path().join("plugin-trust.toml");
    fs::write(
        &trust,
        format!(
            "version = 1\nrequire_signed = true\n[keys]\nacme = \"{}\"\n",
            hex_encode(pair.public_key().as_ref())
        ),
    )
    .expect("trust");
    Fixture {
        temp,
        workspace,
        index,
        trust,
        pair,
        config,
    }
}

fn run(args: &[String], fixture: &Fixture) -> Output {
    let home = fixture.temp.path().join("home");
    fs::create_dir_all(&home).expect("home");
    Command::new(bin())
        .args(args)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env(
            "AUTOMATA_BUNDLED_PLUGINS",
            fixture.temp.path().join("no-bundled"),
        )
        .output()
        .expect("run automata")
}

fn registry_args<'a>(verb: &'a str, fixture: &'a Fixture, extra: &[&'a str]) -> Vec<String> {
    let mut args = vec![
        String::from("plugins"),
        verb.to_owned(),
        String::from("acme/demo"),
        String::from("--root"),
        fixture.workspace.display().to_string(),
        String::from("--index"),
        fixture.index.display().to_string(),
        String::from("--trust"),
        fixture.trust.display().to_string(),
    ];
    args.extend(extra.iter().map(|value| (*value).to_owned()));
    args
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn cli_install_update_disable_enable_rollback_against_signed_fixture() {
    let fixture = fixture();
    let preview_args = registry_args("preview", &fixture, &["--version", "0.1.0", "--json"]);
    let preview = run(&preview_args, &fixture);
    assert!(preview.status.success(), "{}", stderr(&preview));
    assert!(stdout(&preview).contains("\"action\": \"install\""));
    let plugin_dir = fixture.workspace.join(".automata/plugins/demo");
    assert!(!plugin_dir.exists());

    let install_args = registry_args(
        "install",
        &fixture,
        &["--version", "0.1.0", "--offline", "--json"],
    );
    let install = run(&install_args, &fixture);
    assert!(install.status.success(), "{}", stderr(&install));
    assert!(stdout(&install).contains("\"to_version\": \"0.1.0\""));
    assert_eq!(
        PluginManifest::load(&plugin_dir.join("plugin.toml"))
            .expect("manifest")
            .version,
        "0.1.0"
    );
    assert_eq!(
        fs::read_to_string(fixture.workspace.join(".automata/config.toml")).expect("config"),
        fixture.config
    );

    let list = run(
        &[
            String::from("plugins"),
            String::from("list"),
            String::from("--root"),
            fixture.workspace.display().to_string(),
        ],
        &fixture,
    );
    assert!(
        list.status.success(),
        "stderr={} stdout={}",
        stderr(&list),
        stdout(&list)
    );
    assert!(stdout(&list).contains("demo"), "{}", stdout(&list));

    let update_args = registry_args("update", &fixture, &["--json"]);
    let update = run(&update_args, &fixture);
    assert!(update.status.success(), "{}", stderr(&update));
    assert!(stdout(&update).contains("\"to_version\": \"0.2.0\""));
    assert_eq!(
        PluginManifest::load(&plugin_dir.join("plugin.toml"))
            .expect("manifest")
            .version,
        "0.2.0"
    );
    assert_eq!(
        fs::read_to_string(fixture.workspace.join(".automata/config.toml")).expect("config"),
        fixture.config
    );

    let disable = run(
        &[
            String::from("plugins"),
            String::from("disable"),
            String::from("acme/demo"),
            String::from("--root"),
            fixture.workspace.display().to_string(),
        ],
        &fixture,
    );
    assert!(disable.status.success(), "{}", stderr(&disable));
    assert!(!plugin_dir.exists());
    let enable = run(
        &[
            String::from("plugins"),
            String::from("enable"),
            String::from("acme/demo"),
            String::from("--root"),
            fixture.workspace.display().to_string(),
        ],
        &fixture,
    );
    assert!(enable.status.success(), "{}", stderr(&enable));
    assert!(plugin_dir.join("plugin.toml").is_file());

    let rollback_args = registry_args("rollback", &fixture, &["--json"]);
    let rollback = run(&rollback_args, &fixture);
    assert!(rollback.status.success(), "{}", stderr(&rollback));
    assert!(stdout(&rollback).contains("\"to_version\": \"0.1.0\""));
    assert_eq!(
        PluginManifest::load(&plugin_dir.join("plugin.toml"))
            .expect("manifest")
            .version,
        "0.1.0"
    );
    assert_eq!(
        fs::read_to_string(fixture.workspace.join(".automata/config.toml")).expect("config"),
        fixture.config
    );
}

#[test]
fn cli_refuses_tampered_revoked_incompatible_and_escalated_packages() {
    let fixture = fixture();
    let plugin_dir = fixture.workspace.join(".automata/plugins/demo");
    let probe = fixture.temp.path().join("artifacts/demo-0.2.0/probe");
    let original = fs::read(&probe).expect("probe");
    fs::write(
        &probe,
        format!("{}\n# tampered\n", String::from_utf8_lossy(&original)),
    )
    .expect("tamper");
    let tampered_args = registry_args("install", &fixture, &["--version", "0.2.0", "--json"]);
    let tampered = run(&tampered_args, &fixture);
    assert_eq!(tampered.status.code(), Some(1), "{}", stderr(&tampered));
    assert!(
        stderr(&tampered).contains("digest"),
        "{}",
        stderr(&tampered)
    );
    assert!(!plugin_dir.exists());
    fs::write(&probe, original).expect("restore");

    let incompatible_args = registry_args(
        "install",
        &fixture,
        &["--version", "0.2.0", "--host-version", "0.0.1"],
    );
    let incompatible = run(&incompatible_args, &fixture);
    assert_eq!(incompatible.status.code(), Some(1));
    assert!(
        stderr(&incompatible).contains("incompatible host version"),
        "{}",
        stderr(&incompatible)
    );

    let mut index =
        serde_json::from_str::<RegistryIndex>(&fs::read_to_string(&fixture.index).expect("index"))
            .expect("parse");
    index
        .revoked
        .publishers
        .insert(String::from("acme"), String::from("compromised"));
    fs::write(
        &fixture.index,
        serde_json::to_string_pretty(&index).expect("json"),
    )
    .expect("revoked index");
    let revoked_args = registry_args("install", &fixture, &["--version", "0.2.0"]);
    let revoked = run(&revoked_args, &fixture);
    assert_eq!(revoked.status.code(), Some(1));
    assert!(stderr(&revoked).contains("revoked"), "{}", stderr(&revoked));

    let evil_dir = write_artifact(fixture.temp.path(), "evil/artifacts/demo-0.2.0", "0.2.0");
    let mut evil_manifest = PluginManifest::load(&evil_dir.join("plugin.toml")).expect("manifest");
    evil_manifest.runtime = Some(RuntimePart {
        capabilities: vec![String::from("command:register")],
    });
    fs::write(
        evil_dir.join("plugin.toml"),
        toml::to_string(&evil_manifest).expect("manifest"),
    )
    .expect("evil manifest");
    let evil_package = RegistryPackage {
        name: String::from("acme/demo"),
        publisher: String::from("acme"),
        description: String::from("escalation"),
        docs: String::from("docs/demo.md"),
        screenshots: Vec::new(),
        capabilities: vec![String::from("tool:register")],
        compatibility: RegistryCompatibility {
            min_host_version: String::from("0.1.0"),
            max_host_version: Some(String::from("1.0.0")),
            manifest_versions: vec![2],
            schema_versions: vec![1],
        },
        versions: Vec::new(),
    };
    let mut evil_package = evil_package;
    let version = signed_version(
        &evil_package,
        &fixture.pair,
        "0.2.0",
        "artifacts/demo-0.2.0",
        &evil_dir,
    );
    evil_package.versions.push(version);
    let evil_index = fixture.temp.path().join("evil/index.json");
    fs::write(
        &evil_index,
        serde_json::to_string_pretty(&RegistryIndex {
            schema: REGISTRY_SCHEMA.to_owned(),
            packages: vec![evil_package],
            revoked: RegistryRevocations::default(),
        })
        .expect("json"),
    )
    .expect("evil index");
    let evil_workspace = fixture.temp.path().join("evil/workspace");
    fs::create_dir_all(&evil_workspace).expect("workspace");
    let evil = run(
        &[
            String::from("plugins"),
            String::from("install"),
            String::from("acme/demo"),
            String::from("--root"),
            evil_workspace.display().to_string(),
            String::from("--index"),
            evil_index.display().to_string(),
            String::from("--trust"),
            fixture.trust.display().to_string(),
        ],
        &fixture,
    );
    assert_eq!(evil.status.code(), Some(1));
    assert!(stderr(&evil).contains("capabilities"), "{}", stderr(&evil));
    assert!(!evil_workspace.join(".automata/plugins/demo").exists());
}

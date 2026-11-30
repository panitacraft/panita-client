use super::*;
use serde_json::{Value, json};

pub(super) fn fixture() -> (Uuid, Uuid, Value) {
    let instance = Uuid::new_v4();
    let version = Uuid::new_v4();
    (
        instance,
        version,
        json!({"data": {
            "instance_id": instance, "version_id": version, "number": 2, "label": null,
            "published_at": "2026-10-25T20:54:25Z", "minecraft_version": "1.21.1",
            "loader": "neoforge", "loader_version": "21.1.264",
            "files": [{"type": "mod", "source": "modrinth", "path": "mods/example.jar",
                "name": "Example", "env": {"client": "optional", "server": "unsupported"},
                "url": "https://cdn.modrinth.com/data/project/versions/version/example.jar",
                "hashes": {"sha1": "a".repeat(40), "sha512": "b".repeat(128)}, "size": 100}],
            "archives": {"defaults": null, "enforced": null}
        }}),
    )
}

#[test]
fn a_manifest_answers_the_variant_that_was_asked_for_and_validates_its_summaries() {
    use crate::catalog::Variant;
    let (id, version, value) = fixture();
    let parse = |value: &Value, variant| {
        Manifest::parse_variant(value.to_string().as_bytes(), id, version, variant)
    };
    // An answer without a variant is Standard, as an older API served it.
    let manifest = parse(&value, Variant::Standard).unwrap_or_else(|_| panic!("standard"));
    assert_eq!(manifest.variant, Variant::Standard);
    assert!(manifest.variants.is_empty());
    // An API that ignored the parameter must never be installed as another variant.
    assert!(parse(&value, Variant::Lite).is_err());
    let mut lite = value.clone();
    lite["data"]["variant"] = json!("lite");
    lite["data"]["variants"] = json!([
        {"id": "lite", "file_count": 1, "size": 100},
        {"id": "standard", "file_count": 2, "size": 200},
        {"id": "deluxe", "file_count": 3, "size": 300},
    ]);
    let parsed = parse(&lite, Variant::Lite).unwrap_or_else(|_| panic!("lite"));
    assert_eq!(parsed.variant, Variant::Lite);
    assert_eq!(
        parsed.summary(Variant::Deluxe).map(|v| v.file_count),
        Some(3)
    );
    assert!(parse(&lite, Variant::Standard).is_err());
    for bad in [
        // The served variant is not among those offered.
        json!([{"id": "standard", "file_count": 2, "size": 200}]),
        // Standard is always offered.
        json!([{"id": "lite", "file_count": 1, "size": 100}]),
        // Unordered or repeated summaries.
        json!([
            {"id": "standard", "file_count": 2, "size": 200},
            {"id": "lite", "file_count": 1, "size": 100},
        ]),
        json!([
            {"id": "lite", "file_count": 1, "size": 100},
            {"id": "lite", "file_count": 1, "size": 100},
            {"id": "standard", "file_count": 2, "size": 200},
        ]),
        // A variant this launcher does not know cannot be summarized.
        json!([{"id": "gold", "file_count": 1, "size": 100}]),
    ] {
        let mut broken = lite.clone();
        broken["data"]["variants"] = bad.clone();
        assert!(parse(&broken, Variant::Lite).is_err(), "{bad}");
    }
}

#[test]
fn manifests_bind_pins_and_reject_hostile_or_incomplete_content() {
    let (id, version, value) = fixture();
    let parse = |value: &Value| Manifest::parse(value.to_string().as_bytes(), id, version);
    let manifest = parse(&value).unwrap_or_else(|_| panic!("manifest"));
    assert!(manifest.supported_loader());
    assert_eq!(manifest.files[0].env.client, Environment::Optional);
    assert!(Manifest::parse(value.to_string().as_bytes(), Uuid::new_v4(), version).is_err());
    for (field, replacement) in [
        ("loader_version", json!("../bad")),
        ("number", json!(0)),
        ("published_at", json!("invalid")),
        ("minecraft_version", Value::Null),
        ("version_id", json!(Uuid::nil())),
        ("label", json!("a".repeat(33))),
    ] {
        let mut bad = value.clone();
        bad["data"][field] = replacement;
        assert!(parse(&bad).is_err(), "{field}");
    }
    for (field, replacement) in [
        ("path", json!("mods/CON.jar")),
        ("path", json!("mods/../escape.jar")),
        ("path", json!("mods\\escape.jar")),
        ("path", json!("mods/sub/file.jar")),
        ("path", json!("resourcepacks/file.zip")),
        ("path", json!("mods/invalid:stream")),
        ("size", json!(MAX_FILE_BYTES + 1)),
        ("hashes", json!({})),
        ("hashes", json!({"sha1": "a".repeat(40)})),
        ("manual", json!(true)),
        ("url", Value::Null),
        ("url", json!("https://evil.test/file")),
        ("env", json!({"client": "future", "server": "required"})),
    ] {
        let mut bad = value.clone();
        bad["data"]["files"][0][field] = replacement;
        assert!(parse(&bad).is_err(), "{field}");
    }
    let mut duplicate = value.clone();
    let mut file = duplicate["data"]["files"][0].clone();
    file["path"] = json!("mods/EXAMPLE.jar");
    duplicate["data"]["files"]
        .as_array_mut()
        .unwrap_or_else(|| panic!("files"))
        .push(file);
    assert!(parse(&duplicate).is_err());
    let mut future = value.clone();
    future["data"]["loader"] = json!("future-loader");
    assert!(
        !parse(&future)
            .unwrap_or_else(|_| panic!("future loader"))
            .supported_loader()
    );
    let mut manual = value.clone();
    manual["data"]["files"][0]["source"] = json!("curseforge");
    manual["data"]["files"][0]["manual"] = json!(true);
    manual["data"]["files"][0]["url"] = Value::Null;
    manual["data"]["files"][0]["curseforge"] = json!({"project_id": 123, "file_id": 456});
    assert!(parse(&manual).is_ok());
}

#[test]
fn initial_urls_and_redirects_have_separate_source_policies() {
    for raw in [
        "http://cdn.modrinth.com/data/p/versions/v/a.jar",
        "https://cdn.modrinth.com.evil.test/data/p/versions/v/a.jar",
        "https://user@cdn.modrinth.com/data/p/versions/v/a.jar",
        "https://cdn.modrinth.com:444/data/p/versions/v/a.jar",
        "https://cdn.modrinth.com/data/p/versions/v/%2e%2e",
        "https://cdn.modrinth.com/data/p/versions/v/a%2fb.jar",
        "https://cdn.modrinth.com/data/p/versions/v/a.jar?token=x",
        "https://cdn.modrinth.com/data/p/versions/v/a.jar#fragment",
    ] {
        assert!(download_url(raw, &Origin::Modrinth).is_err(), "{raw}");
    }
    assert!(
        download_url(
            "https://cdn.modrinth.com/data/p/versions/v/a%20b.jar",
            &Origin::Modrinth
        )
        .is_ok()
    );
    assert!(
        download_url(
            "https://other.supabase.co/storage/v1/object/public/modpacks/a.zip",
            &Origin::Upload
        )
        .is_err()
    );
    assert!(
        download_url(
            "https://release-assets.githubusercontent.com/asset",
            &Origin::Github
        )
        .is_err()
    );
    assert!(
        github_redirect(
            "https://release-assets.githubusercontent.com/asset?signature=x",
            1
        )
        .is_ok()
    );
    assert!(github_redirect("https://evilgithubusercontent.com/asset", 1).is_err());
    assert!(github_redirect("https://release-assets.githubusercontent.com/asset", 4).is_err());
}

fn index() -> Value {
    json!({"formatVersion": 1, "game": "minecraft", "versionId": "pack-1", "name": "Example",
        "dependencies": {"minecraft": "1.21.1", "neoforge": "21.1.264"},
        "files": [{"path": "mods/example.jar", "hashes": {"sha1": "a".repeat(40), "sha512": "b".repeat(128)},
            "downloads": ["https://cdn.modrinth.com/data/p/versions/v/a.jar"], "fileSize": 100}]})
}

#[test]
fn mrpack_index_requires_exact_dependencies_and_both_hashes() {
    let parse = |v: &Value| MrpackIndex::parse(v.to_string().as_bytes());
    let valid = index();
    let duplicate_dependencies = valid.to_string().replace(
        "\"neoforge\":\"21.1.264\"",
        "\"neoforge\":\"21.1.264\",\"neoforge\":\"21.1.265\"",
    );
    assert!(MrpackIndex::parse(duplicate_dependencies.as_bytes()).is_err());
    assert!(
        parse(&valid)
            .unwrap_or_else(|_| panic!("index"))
            .supported_loader()
    );
    for (field, replacement) in [
        ("formatVersion", json!(2)),
        ("game", json!("other")),
        ("dependencies", json!({"neoforge": "21.1.264"})),
        (
            "dependencies",
            json!({"minecraft":"1.21.1", "neoforge":"21.1.264", "forge":"52.0.0"}),
        ),
    ] {
        let mut bad = valid.clone();
        bad[field] = replacement;
        assert!(parse(&bad).is_err(), "{field}");
    }
    for (field, replacement) in [
        ("path", json!("saves/world/level.dat")),
        ("path", json!(".panita/installed.json")),
        ("hashes", json!({"sha1":"a".repeat(40)})),
        ("downloads", json!([])),
        ("downloads", json!(["https://evil.test/file"])),
    ] {
        let mut bad = valid.clone();
        bad["files"][0][field] = replacement;
        assert!(parse(&bad).is_err(), "{field}");
    }
    let mut future = valid;
    future["dependencies"]["future-loader"] = json!("1.0");
    assert!(
        !parse(&future)
            .unwrap_or_else(|_| panic!("future"))
            .supported_loader()
    );
}

#[test]
fn state_retains_deleted_defaults_and_separates_skipped_desired_content() {
    use state::*;
    let id = Uuid::new_v4();
    let hashes = Hashes {
        sha1: None,
        sha512: Some("b".repeat(128)),
    };
    let state = PackState {
        schema: 1,
        id,
        source: PackIdentity::Custom {
            version_id: Uuid::new_v4(),
            published_at: "2026-10-25T20:54:25Z".into(),
            label: None,
            variant: crate::catalog::Variant::Standard,
        },
        minecraft_version: "1.21.1".into(),
        loader: "neoforge".into(),
        loader_version: "21.1.264".into(),
        files: vec![ManagedFile {
            path: "config/example.toml".into(),
            ownership: Ownership::Enforced,
            desired: hashes.clone(),
            size: 100,
            baseline: None,
            optional: false,
        }],
        consumed_defaults: BTreeSet::from(["options.txt".into()]),
        skipped_configuration: vec![SkippedConfiguration {
            path: "config/example.toml".into(),
            desired: hashes,
        }],
        pending: Vec::new(),
    };
    assert!(state.validate(id).is_ok());
    let bytes = serde_json::to_vec(&state).unwrap_or_else(|_| panic!("encode"));
    assert_eq!(
        PackState::decode(&bytes, id).unwrap_or_else(|_| panic!("decode")),
        state
    );
    assert!(PackState::decode(&bytes, Uuid::new_v4()).is_err());
    let mut damaged = state.clone();
    damaged.skipped_configuration.clear();
    assert!(damaged.validate(id).is_err());
    let mut future = serde_json::to_value(&state).unwrap_or_else(|_| panic!("value"));
    future["schema"] = json!(99);
    assert!(PackState::decode(future.to_string().as_bytes(), id).is_err());
    future["schema"] = json!(1);
    future["schema_version"] = json!(1);
    assert!(PackState::decode(future.to_string().as_bytes(), id).is_err());
}

#[test]
fn mrpack_mirrors_are_classified_by_host_and_only_the_known_hosts_pass() {
    for (url, origin) in [
        (
            "https://cdn.modrinth.com/data/p/versions/v/a.jar",
            Origin::Modrinth,
        ),
        (
            "https://github.com/owner/repo/releases/download/v1/a.jar",
            Origin::Github,
        ),
        (
            "https://raw.githubusercontent.com/owner/repo/main/a.jar",
            Origin::Mirror,
        ),
        (
            "https://gitlab.com/owner/repo/-/raw/main/a.jar",
            Origin::Mirror,
        ),
        (
            "https://gitlab.com/owner/repo/-/releases/v1/downloads/a.jar",
            Origin::Mirror,
        ),
    ] {
        assert_eq!(mrpack_origin(url).ok(), Some(origin), "{url}");
    }
    for refused in [
        "http://cdn.modrinth.com/data/p/versions/v/a.jar",
        "https://cdn.modrinth.com/data/p/files/v/a.jar",
        "https://evil.example/data/p/versions/v/a.jar",
        "https://github.com/owner/repo/archive/main.zip",
        "https://raw.githubusercontent.com/owner/repo",
        "https://gitlab.com/owner/repo/a.jar",
        "https://gitlab.com/owner/repo/-/raw/main/a.jar?token=1",
        "https://user:pass@raw.githubusercontent.com/owner/repo/main/a.jar",
        "https://raw.githubusercontent.com:8443/owner/repo/main/a.jar",
        "https://objects.githubusercontent.com/owner/repo/main/a.jar",
    ] {
        assert!(mrpack_origin(refused).is_err(), "{refused}");
    }
    // A public manifest can never claim the mrpack-only policy as its source.
    assert!(serde_json::from_str::<Origin>("\"mirror\"").is_err());
    assert!(serde_json::to_string(&Origin::Mirror).is_err());
    // Every mirror an index lists keeps its own order and policy.
    let file: MrpackFile = serde_json::from_value(json!({"path": "mods/a.jar",
        "hashes": {"sha1": "a".repeat(40), "sha512": "b".repeat(128)},
        "downloads": ["https://cdn.modrinth.com/data/p/versions/v/a.jar",
            "https://raw.githubusercontent.com/owner/repo/main/a.jar"], "fileSize": 1}))
    .unwrap_or_else(|_| panic!("file"));
    assert_eq!(
        file.sources()
            .map(|sources| sources
                .into_iter()
                .map(|(_, origin)| origin)
                .collect::<Vec<_>>())
            .ok(),
        Some(vec![Origin::Modrinth, Origin::Mirror])
    );
}

#[test]
fn unicode_pack_names_are_accepted_but_not_disguised() {
    for name in [
        "resourcepacks/§3Fresh §bFlower Pots.zip",
        "resourcepacks/§3§lC418 Songs Only.zip",
        "config/ünicode.txt",
        "shaderpacks/日本語.zip",
    ] {
        assert!(game_path(name).is_ok(), "{name}");
    }
    for name in [
        "config/evil\u{202E}txt.exe",
        "config/zero\u{200B}width.txt",
        "config/bell\u{0007}.txt",
        "config/line\u{2028}break.txt",
        "config/CON.txt",
        "config/trailing.",
        "../escape.txt",
        "config/back\\slash.txt",
        "saves/world/level.dat",
    ] {
        assert!(game_path(name).is_err(), "{name:?}");
    }
    assert_eq!(path_key("Config/É.txt"), path_key("config/é.txt"));
    assert_eq!(path_key("MODS"), path_key("mods"));
    assert_ne!(path_key("config/a.txt"), path_key("config/b.txt"));
}

#[test]
fn an_index_with_color_coded_resource_pack_names_parses() {
    let file = |path: &str, name: &str| {
        json!({"path": path, "hashes": {"sha1": "a".repeat(40), "sha512": "b".repeat(128)},
            "downloads": [format!("https://cdn.modrinth.com/data/p/versions/v/{name}")], "fileSize": 10})
    };
    let parse = |value: &Value| MrpackIndex::parse(value.to_string().as_bytes());
    let mut value = index();
    let files = value["files"]
        .as_array_mut()
        .unwrap_or_else(|| panic!("files"));
    files.push(file("resourcepacks/§3Fresh §bFlower Pots.zip", "a.zip"));
    files.push(file(
        "resourcepacks/§4Drodi's Blazes FA [V1.2].zip",
        "b.zip",
    ));
    assert!(parse(&value).is_ok());
    // Two spellings of one name would overwrite each other on Windows.
    let files = value["files"]
        .as_array_mut()
        .unwrap_or_else(|| panic!("files"));
    files.push(file("resourcepacks/É.zip", "c.zip"));
    files.push(file("resourcepacks/é.zip", "d.zip"));
    assert!(parse(&value).is_err());
}

#[test]
fn an_installation_made_before_variants_reads_as_standard_and_always_writes_its_variant() {
    use crate::catalog::Variant;
    let id = Uuid::new_v4();
    let version = Uuid::new_v4();
    let legacy = json!({
        "schema": 1, "id": id,
        "source": {"type": "custom", "version_id": version,
            "published_at": "2026-10-25T20:54:25Z", "label": null},
        "minecraft_version": "1.21.1", "loader": "neoforge", "loader_version": "21.1.264",
        "files": [], "consumed_defaults": [], "skipped_configuration": []
    });
    let read = state::PackState::decode(legacy.to_string().as_bytes(), id)
        .unwrap_or_else(|_| panic!("legacy state"));
    assert!(matches!(
        read.source,
        state::PackIdentity::Custom {
            variant: Variant::Standard,
            ..
        }
    ));
    // Standard is written too, so the file always says what it was installed from.
    let written = serde_json::to_value(&read).unwrap_or_default();
    assert_eq!(written["source"]["variant"], json!("standard"));
    let mut lite = read.clone();
    if let state::PackIdentity::Custom { variant, .. } = &mut lite.source {
        *variant = Variant::Lite;
    }
    let written = serde_json::to_vec(&lite).unwrap_or_default();
    let again = state::PackState::decode(&written, id).unwrap_or_else(|_| panic!("lite state"));
    assert_eq!(again, lite);
    // An unknown variant name is damaged data, not a Standard installation.
    let mut unknown = serde_json::to_value(&lite).unwrap_or_default();
    unknown["source"]["variant"] = json!("platinum");
    assert!(state::PackState::decode(unknown.to_string().as_bytes(), id).is_err());
}

//! Ports of `packages/core/test/config/{config,watch,agent,command,skill}.test.ts` behaviors that do
//! not depend on the Effect runtime (discovery, load order, Markdown sources, folds).

use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use oc_config::discovery::{Options, ProjectRoot, Sources, WatchTarget, discover, plan};
use oc_config::fold;
use oc_config::load::{Loader, Patch, update, update_shell};
use oc_config::schema::{Entry, Info};
use oc_config::sources;
use serde_json::json;

struct Tmp(PathBuf);

impl Tmp {
    fn new() -> Tmp {
        let dir = std::env::temp_dir().join(format!("oc-config-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Tmp(oc_util::fs::canonicalize(&dir).unwrap())
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.0.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, content).unwrap();
        p
    }
    fn mkdir(&self, rel: &str) -> PathBuf {
        let p = self.0.join(rel);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn loader(_tmp: &Tmp, directory: &Path, global: &Path, options: Options) -> Loader {
    Loader {
        global_config: global.to_path_buf(),
        home: global.join("home"),
        directory: directory.to_path_buf(),
        options,
        wellknown: None,
        integrations: Vec::new(),
        project_id: None,
    }
}

fn in_fixture(tmp: &Tmp, entry: &Entry) -> bool {
    entry.path().is_none_or(|p| p.starts_with(tmp.path()))
}

fn schema_or_path(entry: &Entry) -> String {
    match entry {
        Entry::Document { info, .. } => info.schema.clone().unwrap_or_default(),
        Entry::Directory { path } => path.to_string_lossy().to_string(),
    }
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(f)
}

#[test]
fn loads_global_and_ancestor_configuration_across_the_project_boundary() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let root = tmp.path().join("repo");
    let parent = root.join("packages");
    let directory = parent.join("app");
    let global_agents = tmp.mkdir("global/home/.agents");
    let global_claude = tmp.mkdir("global/home/.claude");
    std::fs::create_dir_all(&directory).unwrap();
    for d in [".agents", ".claude", ".opencode"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
        std::fs::create_dir_all(directory.join(d)).unwrap();
    }
    tmp.write("opencode.json", r#"{"$schema":"outside"}"#);
    tmp.write("global/opencode.json", r#"{"$schema":"global"}"#);
    tmp.write("repo/opencode.json", r#"{"$schema":"root"}"#);
    tmp.write("repo/packages/opencode.jsonc", r#"{"$schema":"parent"}"#);
    tmp.write("repo/packages/app/opencode.json", r#"{"$schema":"directory"}"#);
    tmp.write("repo/.opencode/opencode.json", r#"{"$schema":"root-dot"}"#);
    tmp.write("repo/packages/app/.opencode/opencode.jsonc", r#"{"$schema":"directory-dot"}"#);

    let l = loader(&tmp, &directory, &global, Options::default());
    let (sources, entries) = block_on(l.entries()).unwrap();
    let entries: Vec<_> = entries.into_iter().filter(|e| in_fixture(&tmp, e)).collect();
    let rendered: Vec<String> = entries.iter().map(schema_or_path).collect();
    let s = |p: &Path| p.to_string_lossy().to_string();
    assert_eq!(rendered, vec![
        "global".to_string(),
        s(&global),
        "outside".into(),
        "root".into(),
        "parent".into(),
        "directory".into(),
        "root-dot".into(),
        s(&root.join(".opencode")),
        "directory-dot".into(),
        s(&directory.join(".opencode")),
    ]);
    let (claude, agents) = sources.compatibility();
    let fixture = |v: Vec<PathBuf>| v.into_iter().filter(|p| p.starts_with(tmp.path())).collect::<Vec<_>>();
    assert_eq!(fixture(agents), vec![global_agents, root.join(".agents"), directory.join(".agents")]);
    assert_eq!(fixture(claude), vec![global_claude, root.join(".claude"), directory.join(".claude")]);
}

#[test]
fn loads_json_then_jsonc_and_caches_nothing_itself() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    tmp.write("opencode.json", r#"{"$schema":"base","providers":{"base":{"name":"Base"}}}"#);
    tmp.write(
        "opencode.jsonc",
        "{\n  // Later files override scalar fields while retaining providers.\n  \"$schema\": \"last\",\n  \"providers\": { \"last\": { \"name\": \"Last\" } },\n}",
    );
    let l = loader(&tmp, tmp.path(), &global, Options::default());
    let (_, entries) = block_on(l.entries()).unwrap();
    let docs: Vec<&Entry> = entries.iter().filter(|e| matches!(e, Entry::Document { .. }) && in_fixture(&tmp, e)).collect();
    assert_eq!(docs.len(), 2);
    assert_eq!(docs.iter().map(|d| schema_or_path(d)).collect::<Vec<_>>(), vec!["base", "last"]);
    assert_eq!(docs[0].path().unwrap(), &tmp.path().join("opencode.json"));
    assert_eq!(fold::latest(&entries, |i| i.schema.as_ref()).map(String::as_str), Some("last"));
}

#[test]
fn returns_only_the_global_directory_when_no_files_exist() {
    let tmp = Tmp::new();
    let global = tmp.path().join("global");
    let l = loader(&tmp, tmp.path(), &global, Options::default());
    let (_, entries) = block_on(l.entries()).unwrap();
    let entries: Vec<_> = entries.into_iter().filter(|e| in_fixture(&tmp, e)).collect();
    assert_eq!(entries, vec![Entry::Directory { path: global }]);
}

#[test]
fn substitutes_environment_variables_and_relative_file_contents() {
    let tmp = Tmp::new();
    let global = tmp.path().join("global");
    let var = format!("OC_CONFIG_TEST_TOKEN_{}", std::process::id());
    let flag = format!("OC_CONFIG_TEST_FLAG_{}", std::process::id());
    // SAFETY: unique variable names, test-local.
    unsafe {
        std::env::set_var(&var, r#"C:\Users\new\"secret""#);
        std::env::set_var(&flag, "false");
    }
    tmp.write("token.txt", "file\n\"token\"\n");
    tmp.write(
        "opencode.jsonc",
        &format!(
            r#"{{
  // Ignored reference: {{file:.}}
  "username": "user-{{env:OC_CONFIG_TEST_MISSING_VAR}}",
  "snapshots": {{env:{flag}}},
  "mcp": {{ "servers": {{ "remote": {{
    "type": "remote", "url": "https://example.com/mcp",
    "headers": {{
      "Authorization": "Bearer {{env:{var}}}",
      "X-Token": "{{file:token.txt}}",
      "X-Missing": "Bearer {{file:~/.opencode-test-missing/key}}",
      "X-Folder": "{{file:.}}"
    }}
  }} }} }}
}}"#
        ),
    );
    let l = loader(&tmp, tmp.path(), &global, Options::default());
    let (_, entries) = block_on(l.entries()).unwrap();
    let info = entries.iter().filter(|e| in_fixture(&tmp, e)).find_map(Entry::info).unwrap();
    assert_eq!(info.username.as_deref(), Some("user-"));
    assert_eq!(info.snapshots, Some(false));
    let encoded = info.to_value();
    assert_eq!(
        encoded["mcp"]["servers"]["remote"]["headers"],
        json!({
            "Authorization": r#"Bearer C:\Users\new\"secret""#,
            "X-Token": "file\n\"token\"",
            "X-Missing": "Bearer ",
            "X-Folder": "",
        })
    );
}

#[test]
fn missing_file_reference_substitutes_empty() {
    let tmp = Tmp::new();
    let global = tmp.path().join("global");
    tmp.write("opencode.json", r#"{"username":"{file:nope.txt}","shell":"kept"}"#);
    let l = loader(&tmp, tmp.path(), &global, Options::default());
    let (_, entries) = block_on(l.entries()).unwrap();
    let info = entries.iter().filter(|e| in_fixture(&tmp, e)).find_map(Entry::info).unwrap();
    assert_eq!((info.username.as_deref(), info.shell.as_deref()), (Some(""), Some("kept")));
}

#[test]
fn does_not_load_legacy_config_json_and_ignores_invalid_files() {
    let tmp = Tmp::new();
    let global = tmp.path().join("global");
    tmp.write("config.json", r#"{"$schema":"legacy"}"#);
    tmp.write("opencode.json", r#"{"$schema":"base"}"#);
    tmp.write("opencode.jsonc", "{ invalid");
    let l = loader(&tmp, tmp.path(), &global, Options::default());
    let (sources, entries) = block_on(l.entries()).unwrap();
    let docs: Vec<String> =
        entries.iter().filter(|e| in_fixture(&tmp, e) && e.info().is_some()).map(schema_or_path).collect();
    assert_eq!(docs, vec!["base"]);
    assert!(plan(&sources).contains(&WatchTarget::Entries {
        path: tmp.path().to_path_buf(),
        kind: oc_config::discovery::EntriesKind::Entries,
        names: vec![".agents", ".claude", ".opencode", "opencode.json", "opencode.jsonc"]
            .into_iter()
            .map(String::from)
            .collect(),
    }));
}

#[test]
fn explicit_file_ranks_below_project_files_and_content_is_highest() {
    let tmp = Tmp::new();
    let global = tmp.path().join("global");
    let project = tmp.mkdir("project");
    tmp.write("project/opencode.json", r#"{"shell":"project"}"#);
    let explicit = tmp.write("custom/explicit.json", r#"{"shell":"explicit","username":"explicit"}"#);
    let options = Options {
        file: Some(explicit.to_string_lossy().to_string()),
        content: Some(r#"{"default_agent":"content"}"#.into()),
        ..Default::default()
    };
    let l = loader(&tmp, &project, &global, options);
    let (_, entries) = block_on(l.entries()).unwrap();
    assert_eq!(fold::shell(&entries), Some("project"));
    assert_eq!(fold::latest(&entries, |i| i.username.as_ref()).map(String::as_str), Some("explicit"));
    assert_eq!(fold::default_agent(&entries), Some("content"));
    let last = entries.last().unwrap();
    assert!(matches!(last, Entry::Document { integration: None, path: None, .. }));
}

#[test]
fn project_false_skips_the_walk_and_global_false_skips_global() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    tmp.write("global/opencode.json", r#"{"shell":"global"}"#);
    tmp.write("opencode.json", r#"{"shell":"project"}"#);
    let l = loader(&tmp, tmp.path(), &global, Options { project: Some(false), ..Default::default() });
    let (sources, entries) = block_on(l.entries()).unwrap();
    assert!(sources.direct.is_empty());
    assert_eq!(fold::shell(&entries), Some("global"));
    let l = loader(&tmp, tmp.path(), &global, Options { global: Some(false), ..Default::default() });
    let (sources, entries) = block_on(l.entries()).unwrap();
    assert!(sources.global.is_none());
    assert_eq!(fold::shell(&entries), Some("project"));
    assert!(sources.claude.iter().all(|p| !p.starts_with(global.join("home"))));
}

#[test]
fn deduplicates_global_ecosystem_directories_found_during_upward_discovery() {
    let tmp = Tmp::new();
    let global = tmp.path().join("global");
    let home = global.join("home");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(home.join(".agents")).unwrap();
    let project = home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let sources = discover(&global, &home, &project, &Options::default());
    let (claude, agents) = sources.compatibility();
    assert_eq!(claude, vec![home.join(".claude")]);
    assert_eq!(agents, vec![home.join(".agents")]);
}

#[test]
fn excludes_claude_directories_when_claude_is_disabled() {
    let tmp = Tmp::new();
    let global = tmp.path().join("global");
    let home = global.join("home");
    let project = tmp.path().join("project");
    for dir in [home.join(".claude"), home.join(".agents"), project.join(".claude"), project.join(".agents")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let in_tmp = |items: Vec<PathBuf>| items.into_iter().filter(|p| p.starts_with(tmp.path())).collect::<Vec<_>>();
    // Fixture control: both global and project claude dirs are found by default.
    let (claude, _) = discover(&global, &home, &project, &Options::default()).compatibility();
    assert_eq!(in_tmp(claude), vec![home.join(".claude"), project.join(".claude")]);
    let sources = discover(&global, &home, &project, &Options { claude: Some(false), ..Default::default() });
    let (claude, agents) = sources.compatibility();
    assert!(claude.is_empty());
    assert_eq!(in_tmp(agents), vec![home.join(".agents"), project.join(".agents")]);
}

// Filesystem sandboxes deny reads outside the project. Simulate a denied discovery root with a
// symlink into an unsearchable directory, which makes realpath fail with EACCES.
#[cfg(unix)]
#[test]
fn treats_unreadable_discovery_roots_as_absent() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc_geteuid() } == 0 {
        return;
    }
    let tmp = Tmp::new();
    let global = tmp.path().join("global");
    let home = global.join("home");
    let project = home.join("project");
    let locked = tmp.mkdir("locked");
    std::fs::create_dir_all(locked.join("agents")).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("opencode.json"), r#"{"shell":"project"}"#).unwrap();
    std::os::unix::fs::symlink(locked.join("agents"), home.join(".agents")).unwrap();
    std::os::unix::fs::symlink(locked.join("agents"), project.join(".opencode")).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let l = loader(&tmp, &project, &global, Options::default());
    let result = block_on(l.entries());
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (_, entries) = result.unwrap();
    let shells: Vec<&str> = entries.iter().filter_map(Entry::info).filter_map(|i| i.shell.as_deref()).collect();
    assert_eq!(shells, vec!["project"]);
}

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "geteuid"]
    fn libc_geteuid() -> u32;
}

/// `config.test.ts` (2.2.5): only managed policy can withhold what an integration document supplies, by
/// `integration.use` on `<integration>#<account>`; a withheld document keeps its policies.
#[test]
fn managed_integration_use_withholds_integration_documents_but_keeps_their_policies() {
    use oc_config::discovery::System;
    use oc_config::schema::IntegrationSource;
    let tmp = Tmp::new();
    let system = tmp.mkdir("system");
    let global = tmp.mkdir("global");
    let project = tmp.mkdir("project");
    let console = |account: Option<&str>| Entry::Document {
        path: None,
        info: Info::from_value(&json!({
            "providers": { "acme": { "name": "Acme" } },
            "policies": [{ "action": "tool.use", "resource": "shell:*", "effect": "deny" }],
        }))
        .unwrap(),
        integration: Some(IntegrationSource {
            integration_id: "opencode".into(),
            connection: json!({"type": "credential", "id": "crd_1", "label": "Acme", "method": "oauth"}),
            organization: Some("Acme".into()),
            account: account.map(String::from),
        }),
        wellknown: None,
    };
    let policy = |resource: &str| json!({ "policies": [{ "action": "integration.use", "resource": resource, "effect": "deny" }] });
    let load = |account: Option<&str>| {
        let mut l = loader(&tmp, &project, &global, Options { system: System::Path(system.clone()), ..Default::default() });
        l.integrations = vec![console(account)];
        let (_, entries) = block_on(l.entries()).unwrap();
        entries.into_iter().find(|e| e.integration().is_some()).unwrap()
    };
    // A deny on the organization's account withholds everything but the policies.
    tmp.write("system/opencode.json", &policy("opencode#org_1").to_string());
    let withheld = load(Some("org_1"));
    let info = withheld.info().unwrap();
    assert!(info.providers.is_none());
    assert_eq!(info.policies.as_ref().map(Vec::len), Some(1));
    assert!(load(Some("org_2")).info().unwrap().providers.is_some());
    // A bare id matches only connectionless use.
    tmp.write("system/opencode.json", &policy("opencode").to_string());
    assert!(load(Some("org_1")).info().unwrap().providers.is_some());
    assert!(load(None).info().unwrap().providers.is_none());
    // A project file cannot withhold it.
    tmp.write("system/opencode.json", "{}");
    tmp.write("project/opencode.json", &policy("*").to_string());
    assert!(load(Some("org_1")).info().unwrap().providers.is_some());
}

#[test]
fn loads_system_configuration_at_highest_priority() {
    use oc_config::discovery::System;
    use oc_config::policy::{decision, statements};
    use oc_config::schema::{PolicyAction, PolicyEffect};
    let tmp = Tmp::new();
    let system = tmp.mkdir("system");
    let global = tmp.mkdir("global");
    let project = tmp.mkdir("project");
    let tool = |effect: &str| json!({ "action": "tool.use", "resource": "shell:*", "effect": effect });
    tmp.write(
        "system/opencode.json",
        &json!({ "shell": "system", "username": "system-user", "experimental": { "policies": [tool("deny")] } }).to_string(),
    );
    tmp.write("global/opencode.json", r#"{"shell":"global"}"#);
    tmp.write("project/opencode.json", &json!({ "shell": "project", "experimental": { "policies": [tool("allow")] } }).to_string());
    let l = loader(&tmp, &project, &global, Options { system: System::Path(system.clone()), ..Default::default() });
    let (sources, entries) = block_on(l.entries()).unwrap();
    let shells: Vec<&str> = entries.iter().filter_map(Entry::info).filter_map(|i| i.shell.as_deref()).collect();
    assert_eq!(shells, vec!["global", "project", "system"]);
    let directories: Vec<&Path> = entries
        .iter()
        .filter_map(|e| match e {
            Entry::Directory { path } => Some(path.as_path()),
            _ => None,
        })
        .collect();
    assert_eq!(directories, vec![global.as_path(), system.as_path()]);
    assert_eq!(fold::shell(&entries), Some("system"));
    assert_eq!(fold::latest(&entries, |i| i.username.as_ref()).map(String::as_str), Some("system-user"));
    let policies = statements(&entries);
    assert_eq!(decision(&policies, PolicyAction::ToolUse, "shell:ls"), PolicyEffect::Deny);
    assert_eq!(sources.system, Some(ProjectRoot { path: system.clone(), present: true }));
    // The system directory is watched like the global one.
    assert!(plan(&sources).iter().any(|t| matches!(t, WatchTarget::Directory { path, .. } if path == &system)));

    let l = loader(&tmp, &project, &global, Options { system: System::Off, ..Default::default() });
    let (_, entries) = block_on(l.entries()).unwrap();
    let shells: Vec<&str> = entries.iter().filter_map(Entry::info).filter_map(|i| i.shell.as_deref()).collect();
    assert_eq!(shells, vec!["global", "project"]);
    // A location at the system directory skips the project walk: only its own nested entries are read (2.4.5, #68342).
    let sources = discover(&global, &global.join("home"), &system, &Options { system: System::Path(system.clone()), ..Default::default() });
    assert!(!sources.project.is_empty());
    assert!(sources.project.iter().all(|r| r.path.parent() == Some(system.as_path()) && !r.present), "{:?}", sources.project);
    assert!(sources.direct.iter().all(|path| path.parent() == Some(system.as_path())), "{:?}", sources.direct);
    // `global: false` skips the system directory too.
    let sources = discover(&global, &global.join("home"), &project, &Options { system: System::Path(system.clone()), global: Some(false), ..Default::default() });
    assert!(sources.system.is_none());
}

#[test]
fn resolves_the_system_configuration_directory_per_platform() {
    use oc_config::discovery::system_directory;
    let windows = || -> String { unreachable!("only Windows reads its directory") };
    assert_eq!(system_directory("darwin", windows), PathBuf::from("/Library/Application Support/opencode"));
    assert_eq!(system_directory("linux", windows), PathBuf::from("/etc/opencode"));
}

#[test]
fn resolves_the_windows_system_directory_from_the_windows_directory_never_the_environment() {
    use oc_config::discovery::system_directory;
    // The environment's `ProgramData` is never read: only the root of the Windows directory counts.
    assert_eq!(system_directory("win32", || "E:\\WINDOWS".into()), PathBuf::from("E:\\ProgramData\\opencode"));
    assert_eq!(system_directory("win32", || "C:\\Windows".into()), PathBuf::from("C:\\ProgramData\\opencode"));
    assert_eq!(
        system_directory("win32", || "\\\\host\\share\\Windows".into()),
        PathBuf::from("\\\\host\\share\\ProgramData\\opencode")
    );
    // Off Windows the kernel isn't asked; ocd assumes Windows' default directory like upstream's Node build.
    if !cfg!(windows) {
        assert_eq!(oc_config::host::windows_directory(), "C:\\Windows");
    }
}

#[test]
fn resolves_macos_managed_preferences_with_user_specific_profiles_first() {
    assert_eq!(
        oc_config::discovery::preference_paths("alice"),
        [
            PathBuf::from("/Library/Managed Preferences/alice/ai.opencode.managed.plist"),
            PathBuf::from("/Library/Managed Preferences/ai.opencode.managed.plist"),
        ]
    );
}

#[test]
fn checks_per_user_managed_preferences_only_for_a_name_that_is_one_path_segment() {
    let machine = PathBuf::from("/Library/Managed Preferences/ai.opencode.managed.plist");
    for user in ["", ".", "..", "../../tmp/evil", "a/b", "a\0b"] {
        assert_eq!(oc_config::discovery::preference_paths(user), [machine.clone()], "{user:?}");
    }
    // Posix separators whatever the build (#69173).
    assert_eq!(
        oc_config::discovery::preference_paths("alex")[0].to_string_lossy(),
        "/Library/Managed Preferences/alex/ai.opencode.managed.plist"
    );
}

/// The account comes from the user database, never `$USER`: a child with a forged `$USER` still reads its own
/// account. Upstream checks the same against `/usr/bin/id -un` on macOS only; this runs on any Unix.
#[cfg(unix)]
#[test]
fn reads_the_managed_preferences_account_from_the_effective_user_never_user() {
    if std::env::var("OCD_HOST_USER_PROBE").is_ok() {
        println!("probe:{}", oc_config::host::user_name());
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "reads_the_managed_preferences_account_from_the_effective_user_never_user", "--nocapture"])
        .env("OCD_HOST_USER_PROBE", "1")
        .env("USER", "../../tmp/evil")
        .env("LOGNAME", "../../tmp/evil")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let probed = stdout.lines().find_map(|l| l.strip_prefix("probe:")).expect("probe output").to_string();
    let id = std::process::Command::new("id").arg("-un").output();
    if let Ok(id) = &id && id.status.success() {
        assert_eq!(probed, String::from_utf8_lossy(&id.stdout).trim());
    }
    assert_ne!(probed, "../../tmp/evil");
}

#[test]
fn strips_mdm_payload_metadata_from_managed_preferences() {
    let stripped = oc_config::discovery::strip_preference_metadata(
        &json!({
            "PayloadDisplayName": "OpenCode",
            "PayloadIdentifier": "ai.opencode.managed",
            "PayloadType": "ai.opencode.managed",
            "PayloadUUID": "00000000-0000-0000-0000-000000000000",
            "PayloadVersion": 1,
            "_manualProfile": true,
            "share": "disabled",
        })
        .to_string(),
    );
    assert_eq!(serde_json::from_str::<serde_json::Value>(&stripped).unwrap(), json!({ "share": "disabled" }));
}

// config.test.ts (2.6.4, #69529): the Windows Group Policy key's `Config` string is a managed document. The host's
// registry is never read here: the value is handed in as the reader would return it.
#[test]
fn reads_managed_config_from_the_policy_registry_value() {
    use oc_config::load::{References, load_registry};
    assert_eq!(oc_config::host::REGISTRY_KEY, "HKLM\\SOFTWARE\\Policies\\opencode");
    let references = References::default();
    let entries = load_registry(Ok(Some("{\r\n  \"share\": \"disabled\"\r\n}".into())), &references);
    let [Entry::Document { path: None, info, .. }] = &entries[..] else { panic!("{entries:?}") };
    assert_eq!(serde_json::to_value(&info.share).unwrap(), json!("disabled"));
    // No value, a failed read and a value that isn't config give nothing.
    assert!(load_registry(Ok(None), &references).is_empty());
    assert!(load_registry(Err("RegGetValueW failed with status 5".into()), &references).is_empty());
    assert!(load_registry(Ok(Some("not json".into())), &references).is_empty());
    // Group Policy is platform discovery: only on Windows, and never with a custom system directory or `system: false`.
    let tmp = Tmp::new();
    let dir = tmp.mkdir("project");
    let custom = Options { system: oc_config::discovery::System::Path(tmp.path().join("system")), ..Options::default() };
    assert!(!discover(&tmp.path().join("global"), &tmp.path().join("home"), &dir, &custom).registry);
    assert!(!discover(&tmp.path().join("global"), &tmp.path().join("home"), &dir, &Options::default()).registry);
}

#[test]
fn global_directory_as_location_skips_the_walk() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let sources = discover(&global, &global.join("home"), &global, &Options::default());
    // Only its own nested `.opencode` (2.4.5, #68342); its files are the global ones.
    assert!(sources.direct.is_empty());
    assert_eq!(sources.project, vec![ProjectRoot { path: global.join(".opencode"), present: false }]);
}

// config.test.ts "loads the project .opencode inside the global config directory when it is the location" (2.4.5,
// #68342): the global dir is also the server's base configuration, so its ancestors stay out.
#[test]
fn loads_the_project_opencode_inside_the_global_config_directory() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let project = tmp.mkdir("global/.opencode");
    tmp.mkdir(".opencode");
    tmp.write("global/opencode.json", r#"{"$schema":"global"}"#);
    tmp.write("global/.opencode/opencode.json", r#"{"$schema":"project"}"#);
    tmp.write("opencode.json", r#"{"$schema":"ancestor"}"#);
    tmp.write(".opencode/opencode.json", r#"{"$schema":"ancestor"}"#);
    let l = loader(&tmp, &global, &global, Options::default());
    let (_, entries) = block_on(l.entries()).unwrap();
    let entries: Vec<_> = entries.into_iter().filter(|e| in_fixture(&tmp, e)).collect();
    let directories: Vec<PathBuf> =
        entries.iter().filter(|e| matches!(e, Entry::Directory { .. })).map(|e| e.path().unwrap().clone()).collect();
    assert_eq!(directories, vec![global.clone(), project]);
    let documents: Vec<String> = entries.iter().filter(|e| matches!(e, Entry::Document { .. })).map(schema_or_path).collect();
    assert_eq!(documents, vec!["global", "project"]);
}

// --- watch.test.ts -------------------------------------------------------------------------------

fn watch_sources() -> (PathBuf, PathBuf, Sources) {
    let project = PathBuf::from("/watch-plan-project");
    let root = project.join(".opencode");
    let sources = Sources {
        system: None,
        preferences: None,
        registry: false,
        global: None,
        explicit: None,
        direct: vec![project.join("opencode.json"), project.join("opencode.jsonc")],
        project: vec![ProjectRoot { path: root.clone(), present: false }],
        claude: vec![project.join(".claude")],
        agents: vec![project.join(".agents")],
    };
    (project, root, sources)
}

#[test]
fn watch_plan_groups_missing_candidates_and_keeps_parent_watches() {
    let (project, root, sources) = watch_sources();
    let missing = plan(&sources);
    assert_eq!(
        serde_json::to_value(&missing).unwrap(),
        json!([{ "path": project, "type": "entries", "names": [".agents", ".claude", ".opencode", "opencode.json", "opencode.jsonc"] }])
    );
    let present = plan(&Sources { project: vec![ProjectRoot { path: root.clone(), present: true }], ..sources.clone() });
    let ignore = json!(["node_modules", ".git", ".venv", "venv", "__pycache__", "**/{node_modules,.git,.venv,venv,__pycache__}/**"]);
    let mut expected = vec![json!({ "path": root, "type": "directory", "ignore": ignore })];
    expected.push(serde_json::to_value(&missing[0]).unwrap());
    assert_eq!(serde_json::to_value(&present).unwrap(), json!(expected));
    let key = format!(r#"{{"path":{},"type":"directory","ignore":["node_modules",".git",".venv","venv","__pycache__","**/{{node_modules,.git,.venv,venv,__pycache__}}/**"]}}"#, json!(root));
    assert_eq!(present[0].key(), key);
    let system = project.join("system-opencode");
    let with_system = plan(&Sources {
        system: Some(ProjectRoot { path: system.clone(), present: true }),
        project: vec![ProjectRoot { path: root.clone(), present: true }],
        ..sources.clone()
    });
    assert_eq!(
        serde_json::to_value(&with_system).unwrap(),
        json!([
            { "path": system, "type": "directory", "ignore": ignore },
            { "path": root, "type": "directory", "ignore": ignore },
            { "path": project, "type": "entries", "names": [".agents", ".claude", ".opencode", "opencode.json", "opencode.jsonc", "system-opencode"] },
        ])
    );
}

#[test]
fn watch_plan_adds_explicit_files_only_when_not_covered() {
    let (_, root, sources) = watch_sources();
    assert_eq!(plan(&Sources { explicit: Some(sources.direct[0].clone()), ..sources.clone() }), plan(&sources));
    let present = Sources { project: vec![ProjectRoot { path: root.clone(), present: true }], ..sources.clone() };
    assert_eq!(plan(&Sources { explicit: Some(root.join("custom.json")), ..present.clone() }), plan(&present));
    let external = PathBuf::from("/watch-plan-external");
    let with = plan(&Sources { explicit: Some(external.join("custom.json")), ..sources });
    assert!(with.contains(&WatchTarget::Entries {
        path: external,
        kind: oc_config::discovery::EntriesKind::Entries,
        names: vec!["custom.json".into()],
    }));
}

// --- Markdown agents -------------------------------------------------------------------------------

#[test]
fn loads_legacy_and_native_file_based_agents() {
    let tmp = Tmp::new();
    tmp.write(
        "agents/reviewer.md",
        "---\nmodel: openrouter/openai/gpt-5\ndescription: Markdown description\ntemperature: 0.5\ntools:\n  write: false\n---\nReview carefully.",
    );
    tmp.write("agents/team/helper.md", "Help the team.");
    tmp.write(
        "agents/native.md",
        "---\nvariant: high\nrequest:\n  headers:\n    x-agent: native\n  body:\n    effort: high\npermissions:\n  - action: edit\n    resource: \"*\"\n    effect: deny\n---\nUse native v2 fields.",
    );
    tmp.write("agents/disabled.md", "---\ndisabled: true\n---\nDisabled");
    tmp.write("agents/empty.md", "");
    tmp.write("modes/plan.md", "Make a plan.");
    // 2.2.7: dependency and VCS directories under an agent folder are skipped.
    tmp.write("agents/.opencode/node_modules/probe/README.md", "# Dependency README");
    let json_doc = Entry::Document {
        integration: None,
        path: None,
        info: Info::from_value(&json!({ "agents": { "reviewer": { "description": "JSON description" } } })).unwrap(),
        wellknown: None,
    };
    let entries = vec![json_doc, Entry::Directory { path: tmp.path().to_path_buf() }];
    let docs = sources::agent_documents(&entries);
    let mut existing = IndexMap::new();
    existing.insert("build".to_string(), fold::AgentState::default());
    let folded = fold::agents(&docs, Path::new("/home/u"), existing);
    let reviewer = &folded.agents["reviewer"];
    let model = reviewer.model.as_ref().unwrap();
    assert_eq!((model.provider_id.as_str(), model.model.as_str()), ("openrouter", "openai/gpt-5"));
    assert_eq!(reviewer.system.as_deref(), Some("Review carefully."));
    assert_eq!(reviewer.description.as_deref(), Some("Markdown description"));
    assert_eq!(reviewer.body.get("temperature"), Some(&json!(0.5)));
    assert_eq!(serde_json::to_value(&reviewer.permissions).unwrap(), json!([{ "action": "edit", "resource": "*", "effect": "deny" }]));
    assert_eq!(folded.agents["team/helper"].system.as_deref(), Some("Help the team."));
    let native = &folded.agents["native"];
    assert_eq!(native.system.as_deref(), Some("Use native v2 fields."));
    assert_eq!(native.headers.get("x-agent").map(String::as_str), Some("native"));
    assert_eq!(native.body.get("effort"), Some(&json!("high")));
    assert!(native.model.is_none());
    assert!(!folded.agents.contains_key("disabled"));
    assert!(!folded.agents.contains_key("empty"));
    assert!(!folded.agents.contains_key(".opencode/node_modules/probe/README"));
    assert_eq!(folded.agents["plan"].mode, Some(oc_config::schema::AgentMode::Primary));
    assert!(folded.agents.contains_key("build"));
}

#[test]
fn markdown_agent_model_variant_forms() {
    let tmp = Tmp::new();
    let cases = [
        ("model: example/chat\nvariant: high", Some("example/chat#high")),
        ("model: example/chat", Some("example/chat")),
        ("model: example/chat#high", Some("example/chat#high")),
        ("model:\n  providerID: example\n  model: chat\n  variant: high", Some("example/chat#high")),
        ("variant: high", None),
        ("model: example/chat#high\nvariant: low", Some("example/chat#high")),
    ];
    for (i, (frontmatter, expected)) in cases.into_iter().enumerate() {
        let file = tmp.write(&format!("agents/a{i}.md"), &format!("---\n{frontmatter}\n---\nBody"));
        let entry = sources::decode_agent_file(tmp.path(), &file, false, &std::fs::read_to_string(&file).unwrap())
            .unwrap_or_else(|| panic!("case {i}"));
        let agent = &entry.info().unwrap().agents.as_ref().unwrap()[&format!("a{i}")];
        let rendered = agent.model.as_ref().map(|m| match &m.variant {
            Some(v) => format!("{}/{}#{}", m.provider_id, m.model, v),
            None => format!("{}/{}", m.provider_id, m.model),
        });
        assert_eq!(rendered.as_deref(), expected, "case {i}");
    }
}

#[test]
fn markdown_agent_flow_collections_alongside_unquoted_colon_descriptions() {
    let tmp = Tmp::new();
    let content = "---\ndescription: Review changes. Keywords: review, audit\nmodel: { providerID: example, model: chat, variant: high }\npermissions: [{ action: edit, resource: \"*\", effect: deny }]\n---\nBody";
    let file = tmp.write("agents/review.md", content);
    let entry = sources::decode_agent_file(tmp.path(), &file, false, content).unwrap();
    let agent = &entry.info().unwrap().agents.as_ref().unwrap()["review"];
    assert_eq!(agent.description.as_deref(), Some("Review changes. Keywords: review, audit"));
    let model = agent.model.as_ref().unwrap();
    assert_eq!((model.provider_id.as_str(), model.model.as_str(), model.variant.as_deref()), ("example", "chat", Some("high")));
    let permissions = serde_json::to_value(&agent.permissions).unwrap();
    assert!(permissions.as_array().unwrap().contains(&json!({"action": "edit", "resource": "*", "effect": "deny"})), "{permissions}");
}

// agent.ts (2.4.1): agent files' native rules may still name the media tools by their old experimental names.
#[test]
fn markdown_agent_renames_old_media_tool_rules() {
    let tmp = Tmp::new();
    let content = "---\ndescription: Paints\npermissions: [{ action: experimental_image_generate, resource: \"*\", effect: deny }, { action: experimental_video_generate, resource: \"*\", effect: ask }]\n---\nBody";
    let file = tmp.write("agents/paint.md", content);
    let entry = sources::decode_agent_file(tmp.path(), &file, false, content).unwrap();
    let agent = &entry.info().unwrap().agents.as_ref().unwrap()["paint"];
    let permissions = serde_json::to_value(&agent.permissions).unwrap();
    assert_eq!(
        permissions,
        json!([
            { "action": "generate_image", "resource": "*", "effect": "deny" },
            { "action": "generate_video", "resource": "*", "effect": "ask" },
        ])
    );
}

#[test]
fn markdown_command_legacy_variant() {
    let tmp = Tmp::new();
    for (frontmatter, expected) in [
        // merges a separate legacy variant
        ("model: example/chat\nvariant: high", "high"),
        // keeps an embedded variant over a separate one
        ("model: example/chat#low\nvariant: high", "low"),
    ] {
        let content = format!("---\n{frontmatter}\n---\nProbe.");
        let file = tmp.write("commands/probe.md", &content);
        let (name, command) = sources::decode_command_file(tmp.path(), &file, &content).unwrap();
        assert_eq!(name, "probe");
        let model = command.model.unwrap();
        assert_eq!((model.provider_id.as_str(), model.model.as_str(), model.variant.as_deref()), ("example", "chat", Some(expected)));
    }
}

#[test]
fn named_color_tokens_are_ignored_natively_but_migrated_for_v1() {
    // An unsupported color, such as a V1 theme name, drops only the color (6a5f15ad5).
    let info = Info::from_value(&json!({ "agents": { "r": { "description": "Reviews", "color": "warning" } } })).unwrap();
    let agent = &info.agents.as_ref().unwrap()["r"];
    assert_eq!((agent.description.as_deref(), agent.color.as_deref()), (Some("Reviews"), None));
    let info = Info::from_value(&json!({ "agents": { "r": { "color": 42 } } })).unwrap();
    assert_eq!(info.agents.as_ref().unwrap()["r"].color, None);
    let tmp = Tmp::new();
    let file = tmp.write("agent/r.md", "---\ncolor: warning\nhidden: true\n---\nx");
    // `color` + `hidden` are native fields, so the native decode keeps the agent without the named token.
    let native = sources::decode_agent_file(tmp.path(), &file, false, "---\ncolor: warning\n---\nx").unwrap();
    assert_eq!(native.info().unwrap().agents.as_ref().unwrap()["r"].color, None);
    let legacy = sources::decode_agent_file(tmp.path(), &file, false, "---\ncolor: warning\ntemperature: 1\n---\nx").unwrap();
    assert_eq!(legacy.info().unwrap().agents.as_ref().unwrap()["r"].color.as_deref(), Some("#aaaaaa"));
}

#[test]
fn agent_permissions_expand_home_for_path_actions() {
    let entries = vec![Entry::Document {
        integration: None,
        path: None,
        info: Info::from_value(&json!({
            "permissions": [
                { "action": "read", "resource": "~/secret/**", "effect": "deny" },
                { "action": "shell", "resource": "$HOME/x", "effect": "deny" },
                { "action": "external_directory", "resource": "$HOME", "effect": "allow" },
            ],
            "agents": { "custom": { "permissions": [{ "action": "edit", "resource": "~", "effect": "ask" }] }, "gone": { "disabled": true } },
        }))
        .unwrap(),
        wellknown: None,
    }];
    let mut existing = IndexMap::new();
    existing.insert("gone".to_string(), fold::AgentState::default());
    let folded = fold::agents(&entries, Path::new("/home/u"), existing);
    assert!(!folded.agents.contains_key("gone"));
    let rules: Vec<(String, String)> =
        folded.agents["custom"].permissions.iter().map(|r| (r.action.clone(), r.resource.clone())).collect();
    assert_eq!(rules, vec![
        ("read".into(), "/home/u/secret/**".into()),
        ("shell".into(), "$HOME/x".into()),
        ("external_directory".into(), "/home/u".into()),
        ("edit".into(), "/home/u".into()),
    ]);
}

// agent.test.ts "reads agent files that use V2 fields as V2"; 2.4.3 (#67051): `name` names the agent.
#[test]
fn reads_agent_files_that_use_v2_fields_as_v2() {
    let tmp = Tmp::new();
    tmp.write(
        "agents/reviewer.md",
        "---\nname: named\ndescription: Named reviewer\npermissions:\n  - action: edit\n    resource: \"*\"\n    effect: deny\n---\nReview only.",
    );
    tmp.write(
        "agents/mixed.md",
        "---\ntools:\n  shell: false\npermissions:\n  - action: edit\n    resource: \"*\"\n    effect: deny\n---\nMixed fields.",
    );
    tmp.write("agents/themed.md", "---\ndescription: Themed\nmode: subagent\ncolor: accent\n---\nUse a theme color.");
    let entries = vec![Entry::Directory { path: tmp.path().to_path_buf() }];
    let folded = fold::agents(&sources::agent_documents(&entries), Path::new("/home/u"), IndexMap::new());
    let deny = json!([{ "action": "edit", "resource": "*", "effect": "deny" }]);
    assert!(!folded.agents.contains_key("reviewer"));
    let named = &folded.agents["named"];
    assert_eq!(named.description.as_deref(), Some("Named reviewer"));
    assert_eq!(named.system.as_deref(), Some("Review only."));
    assert_eq!(serde_json::to_value(&named.permissions).unwrap(), deny);
    assert!(named.body.is_empty());
    let mixed = &folded.agents["mixed"];
    assert_eq!(serde_json::to_value(&mixed.permissions).unwrap(), deny);
    assert!(mixed.body.is_empty());
    let themed = &folded.agents["themed"];
    assert_eq!((themed.system.as_deref(), themed.description.as_deref()), (Some("Use a theme color."), Some("Themed")));
    assert!(themed.color.is_none());
}

// --- Markdown commands -------------------------------------------------------------------------------

#[test]
fn commands_fold_with_markdown_directory_slot() {
    let tmp = Tmp::new();
    tmp.write("commands/review.md", "---\ndescription: Review\nsubtask: true\n---\n\nReview $ARGUMENTS\n");
    tmp.write("command/nested/deploy.md", "Deploy $1");
    tmp.write("commands/bad.md", "---\ntemplate: x\nagent: 1\n---\nBad");
    let entries = vec![
        Entry::Document { integration: None, path: None, info: Info::from_value(&json!({ "commands": { "review": { "template": "old" }, "keep": { "template": "k" } } })).unwrap(), wellknown: None },
        Entry::Directory { path: tmp.path().to_path_buf() },
        Entry::Document { integration: None, path: None, info: Info::from_value(&json!({ "commands": { "keep": { "template": "new" } } })).unwrap(), wellknown: None },
    ];
    let commands = sources::commands(&entries);
    assert_eq!(commands.keys().cloned().collect::<Vec<_>>(), vec!["review", "keep", "nested/deploy"]);
    assert_eq!(commands["review"].template, "Review $ARGUMENTS");
    assert_eq!(commands["review"].subtask, Some(true));
    assert_eq!(commands["keep"].template, "new");
    assert!(sources::is_command_source(&entries, &tmp.path().join("commands/review.md")));
    assert!(!sources::is_agent_source(&entries, &tmp.path().join("commands/review.md")));
}

// --- Skills -----------------------------------------------------------------------------------------

#[test]
fn skill_file_parse_ids_and_flags() {
    let dir = Path::new("/repo/skills");
    let parse = |fm: &str| {
        sources::parse_skill(dir, Path::new("/repo/skills/deploy/SKILL.md"), &format!("---\n{fm}\n---\n# deploy")).unwrap()
    };
    assert_eq!(parse("disable-model-invocation: true").autoinvoke, Some(false));
    assert_eq!(parse("disable-model-invocation: yes").autoinvoke, Some(false));
    assert_eq!(parse("disable-model-invocation: false").autoinvoke, None);
    assert_eq!(parse("disable-model-invocation: maybe").autoinvoke, None);
    assert_eq!(parse("disable-model-invocation: true\nmetadata:\n  opencode/autoinvoke: true").autoinvoke, Some(true));

    let manual = sources::parse_skill(
        dir,
        Path::new("/repo/skills/manual/SKILL.md"),
        "---\nname: Manual\ndescription: Manual only\nmetadata:\n  opencode/autoinvoke: false\n---\n# manual",
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&manual).unwrap(),
        json!({ "id": "manual", "name": "Manual", "description": "Manual only", "autoinvoke": false, "path": "/repo/skills/manual/SKILL.md", "content": "# manual" })
    );
    assert_eq!(sources::parse_skill(dir, Path::new("/repo/skills/foo.md"), "# foo").unwrap().id, "foo");
    let nested = sources::parse_skill(Path::new("/repo/skills/manual"), Path::new("/repo/skills/manual/SKILL.md"), "# manual").unwrap();
    assert_eq!((nested.id.as_str(), nested.name.as_str()), ("manual", "manual"));
    assert_eq!(
        sources::parse_skill(dir, Path::new("/repo/skills/broken.md"), "---\ndescription: foo: bar\nmetadata: [\n---\n# broken"),
        Err(sources::SkillSkip::Markdown)
    );
}

#[test]
fn skill_sources_and_scanning() {
    let tmp = Tmp::new();
    let opencode = tmp.mkdir("opencode");
    tmp.write("opencode/skills/deploy/SKILL.md", "---\ndescription: Deploy\n---\nsteps");
    tmp.write("opencode/skills/quick.md", "quick");
    tmp.write("opencode/skills/deep/nested/notes.md", "ignored");
    let entries = vec![
        Entry::Directory { path: opencode.clone() },
        Entry::Document { integration: None, path: None, info: Info::from_value(&json!({ "skills": ["~/shared", "./relative", "https://example.com/skills", "./relative"] })).unwrap(), wellknown: None },
    ];
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    let sources_ = sources::skill_sources(&entries, &home, &project);
    assert_eq!(serde_json::to_value(&sources_).unwrap(), json!([
        { "type": "directory", "path": opencode.join("skill") },
        { "type": "directory", "path": opencode.join("skills") },
        { "type": "directory", "path": home.join("shared") },
        { "type": "directory", "path": project.join("relative") },
        { "type": "url", "url": "https://example.com/skills" },
    ]));
    let skills = sources::scan_skills(&opencode.join("skills"));
    assert_eq!(skills.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), vec!["deploy", "quick"]);
    tmp.write("claude/skills/review/SKILL.md", "review");
    let compat = sources::compatibility_skills(&[tmp.path().join("claude")], &[tmp.path().join("missing")]);
    assert_eq!(compat.len(), 1);
}

// SkillScan (config/plugin/skill-scan.ts): bounded breadth-first discovery.
#[test]
fn skill_scan_is_bounded() {
    let tmp = Tmp::new();
    let root = tmp.mkdir("skills");
    tmp.write("skills/top.md", "top");
    tmp.write("skills/notes.txt", "x");
    tmp.write("skills/a/SKILL.md", "a");
    // A directory holding SKILL.md is one skill: nothing below it is scanned.
    tmp.write("skills/a/nested/SKILL.md", "nested");
    tmp.write("skills/a/readme.md", "not a skill");
    tmp.write("skills/b/c/d/e/f/SKILL.md", "depth 5");
    tmp.write("skills/b/c/d/e/f/g/h/SKILL.md", "depth 7");
    tmp.write("skills/node_modules/pkg/SKILL.md", "ignored");
    tmp.write("skills/.hidden/SKILL.md", "ignored");
    tmp.write("skills/venv/x/SKILL.md", "ignored");
    tmp.write("skills/deep/notes.md", "nested markdown is not a skill");
    let files: Vec<String> = sources::scan_skill_files(&root)
        .into_iter()
        .map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/"))
        .collect();
    assert_eq!(files, vec!["a/SKILL.md", "b/c/d/e/f/SKILL.md", "top.md"]);
    // A SKILL.md at the root is the root's skill; top-level markdown is then not scanned.
    tmp.write("skills/SKILL.md", "root");
    assert_eq!(sources::scan_skill_files(&root), vec![root.join("SKILL.md")]);
}

// --- Plugins ----------------------------------------------------------------------------------------

#[test]
fn plugin_directory_discovery_and_operations() {
    let tmp = Tmp::new();
    let root = tmp.mkdir("root");
    tmp.write("root/plugin/b.ts", "");
    tmp.write("root/plugin/readme.md", "");
    tmp.mkdir("root/plugins/a-dir");
    tmp.write("root/plugins/c.js", "");
    let file_plugin = tmp.write("files/plugin.ts", "");
    let doc_path = tmp.write("project/opencode.json", "{}");
    let entries = vec![
        Entry::Directory { path: root.clone() },
        Entry::Document {
            integration: None,
            path: Some(doc_path),
            info: Info::from_value(&json!({ "plugins": ["pkg", "-other", "./local", { "package": "x", "options": { "a": 1 } }, file_plugin.to_string_lossy()] })).unwrap(),
            wellknown: None,
        },
    ];
    let ops = sources::plugin_operations(&entries, tmp.path()).unwrap();
    assert_eq!(serde_json::to_value(&ops).unwrap(), json!([
        { "type": "add", "target": root.join("plugin").join("b.ts"), "options": {} },
        { "type": "add", "target": root.join("plugins").join("a-dir"), "options": {} },
        { "type": "add", "target": root.join("plugins").join("c.js"), "options": {} },
        { "type": "add", "target": "pkg", "options": {} },
        { "type": "remove", "target": "other" },
        { "type": "add", "target": tmp.path().join("project").join("local"), "options": {} },
        { "type": "add", "target": "x", "options": { "a": 1 } },
    ]));
    let bad = vec![Entry::Document { integration: None, path: None, info: Info::from_value(&json!({ "plugins": ["-"] })).unwrap(), wellknown: None }];
    assert_eq!(sources::plugin_operations(&bad, tmp.path()).unwrap_err(), "Plugin remove operation requires a target");
}

// supervisor-reload.test.ts (2.6.4, #71382) "prefers nested git worktree plugins without shadowing unrelated or
// ineligible canonical plugins", at the operations the location's config yields.
#[test]
fn a_nested_git_worktree_plugin_shadows_the_canonical_copy() {
    let tmp = Tmp::new();
    let plugin = "export default {}\n";
    tmp.write(".opencode/plugin/demo.ts", plugin);
    tmp.write("repo/.opencode/plugin/demo.ts", plugin);
    tmp.write("repo/.opencode/plugin/only-canonical.ts", plugin);
    tmp.write("repo/.opencode/plugins/empty-pkg/index.ts", plugin);
    tmp.write("repo/.opencode/plugins/tui-pkg/index.ts", plugin);
    tmp.write("repo/explicit-plugin/index.ts", plugin);
    let doc_path = tmp.write("repo/.opencode/opencode.json", r#"{ "plugins": ["../explicit-plugin"] }"#);
    tmp.write("repo/sessions/dev/.opencode/plugin/demo.ts", plugin);
    tmp.mkdir("repo/sessions/dev/.opencode/plugins/empty-pkg");
    tmp.write(
        "repo/sessions/dev/.opencode/plugins/tui-pkg/package.json",
        r#"{ "name": "tui-pkg", "type": "module", "exports": { "./tui": "./tui.js" } }"#,
    );
    tmp.write("repo/sessions/dev/.opencode/plugins/tui-pkg/tui.js", plugin);
    tmp.write("repo/sessions/dev/sub/.opencode/plugin/demo.ts", plugin);
    let repo = tmp.path().join("repo");
    let worktree = repo.join("sessions/dev");
    let sub = worktree.join("sub");
    let doc = Entry::Document {
        integration: None,
        path: Some(doc_path),
        info: Info::from_value(&json!({ "plugins": ["../explicit-plugin"] })).unwrap(),
        wellknown: None,
    };
    // Farthest first, as discovery orders them.
    let entries = vec![
        Entry::Directory { path: tmp.path().join(".opencode") },
        Entry::Directory { path: repo.join(".opencode") },
        doc,
        Entry::Directory { path: worktree.join(".opencode") },
        Entry::Directory { path: sub.join(".opencode") },
    ];
    // By component, so the expected paths written with `/` match Windows' `\` (a target's own separators too).
    let at = |p: PathBuf| p.components().collect::<PathBuf>().to_string_lossy().to_string();
    let targets = |worktree: Option<sources::GitWorktree>| -> Vec<String> {
        sources::plugin_operations_in(&entries, &sub, worktree)
            .unwrap()
            .into_iter()
            .map(|op| match op {
                sources::PluginOperation::Add { target, .. } => at(PathBuf::from(target)),
                sources::PluginOperation::Remove { target } => format!("-{}", at(PathBuf::from(target))),
            })
            .collect()
    };
    let all = targets(None);
    assert!(all.contains(&at(repo.join(".opencode/plugin/demo.ts"))));
    let nested = targets(Some(sources::GitWorktree { canonical: &repo, directory: &worktree }));
    assert_eq!(
        nested,
        [
            at(tmp.path().join(".opencode/plugin/demo.ts")),
            at(repo.join(".opencode/plugin/only-canonical.ts")),
            at(repo.join(".opencode/plugins/empty-pkg")),
            at(repo.join(".opencode/plugins/tui-pkg")),
            at(worktree.join(".opencode/plugin/demo.ts")),
            at(worktree.join(".opencode/plugins/empty-pkg")),
            at(worktree.join(".opencode/plugins/tui-pkg")),
            at(sub.join(".opencode/plugin/demo.ts")),
            at(repo.join("explicit-plugin")),
        ]
    );
    assert_eq!(all.len(), nested.len() + 1);
    // The canonical checkout itself, and a worktree outside it, shadow nothing.
    assert_eq!(targets(Some(sources::GitWorktree { canonical: &repo, directory: &repo })), all);
    let outside = tmp.mkdir("elsewhere");
    assert_eq!(targets(Some(sources::GitWorktree { canonical: &repo, directory: &outside })), all);
}

// --- Folds ------------------------------------------------------------------------------------------

fn doc(value: serde_json::Value) -> Entry {
    Entry::Document { integration: None, path: None, info: Info::from_value(&value).unwrap(), wellknown: None }
}

#[test]
fn per_key_folds() {
    let entries = vec![
        doc(json!({
            "formatter": { "prettier": { "command": ["a"], "environment": { "A": "1" } } },
            "mcp": { "timeout": { "catalog": 1 }, "servers": { "s": { "type": "local", "command": ["x"], "timeout": { "execution": 5 } } } },
            "compaction": { "auto": false, "background": false, "keep": { "tokens": 10 } },
            "media": { "image": { "max_width": 100 } },
            "watcher": { "ignore": ["a"] },
            "tool_output": { "max_lines": 5, "max_bytes": 6 },
            "skills": ["x", "y"],
            "references": { "docs": "./docs", "repo": "github.com/a/b", "bad name": "./x" },
        })),
        doc(json!({
            "formatter": { "prettier": { "extensions": [".ts"], "environment": { "B": "2" } }, "black": { "disabled": true } },
            "mcp": { "timeout": { "startup": 2 }, "servers": { "s": { "type": "remote", "url": "https://x" } } },
            "compaction": { "buffer": 3 },
            "media": { "image": { "auto_resize": false } },
            "watcher": { "ignore": ["b"] },
            "tool_output": { "max_lines": 7 },
            "skills": ["y", "z"],
            "references": { "docs": { "path": "~/d", "hidden": true } },
            "warming": { "interval": "1 minutes" },
        })),
    ];
    let Some(fold::FormatterConfig::Entries(f)) = fold::formatter(&entries) else { panic!() };
    assert_eq!(serde_json::to_value(&f).unwrap(), json!({
        "prettier": { "command": ["a"], "environment": { "A": "1", "B": "2" }, "extensions": [".ts"] },
        "black": { "disabled": true, "environment": {} },
    }));
    let mut reset = entries.clone();
    reset.push(doc(json!({ "formatter": false })));
    assert_eq!(fold::formatter(&reset), Some(fold::FormatterConfig::Enabled(false)));

    let servers = fold::mcp_servers(&entries);
    assert_eq!(serde_json::to_value(&servers).unwrap(), json!({ "s": { "type": "remote", "url": "https://x", "timeout": { "startup": 2, "catalog": 1 } } }));
    assert_eq!(
        fold::compaction(&entries),
        fold::CompactionSettings {
            auto: Some(false),
            background: Some(false),
            buffer: Some(oc_config::schema::CompactionBuffer::Tokens(3)),
            keep: Some(10),
        }
    );
    let image = fold::media_image(&entries);
    assert_eq!((image.auto_resize, image.max_width, image.max_height), (false, 100, 2000));
    assert_eq!(fold::watcher_ignore(&entries), vec!["a", "b"]);
    assert_eq!(fold::tool_output(&entries).unwrap().max_bytes, None);
    assert_eq!(fold::skills(&entries), vec!["x", "y", "z"]);
    // `path.join(home, "d")`.
    let home = Path::new(if cfg!(windows) { r"C:\home\u" } else { "/home/u" });
    let refs = fold::references(&entries, home, Path::new("/loc"));
    assert_eq!(serde_json::to_value(&refs).unwrap(), json!({
        "docs": { "type": "local", "path": home.join("d"), "hidden": true },
        "repo": { "type": "git", "repository": "github.com/a/b" },
    }));
    // `Config.latest(entries, "warming")`: the latest document's whole value, merged with the defaults by the plugin.
    let Some(oc_config::schema::Warming::Settings(w)) = fold::warming(&entries) else { panic!() };
    let Some(oc_config::schema::WarmingInterval::Duration(interval)) = &w.interval else { panic!("{w:?}") };
    assert_eq!(interval.to_millis(), 60_000.0);
    assert_eq!((w.duration, w.prompt.as_deref()), (None, None));
    assert_eq!(fold::warming(&[doc(json!({ "warming": false }))]), Some(&oc_config::schema::Warming::Enabled(false)));
    let later = [doc(json!({ "warming": { "interval": "auto" } })), doc(json!({ "warming": true }))];
    assert_eq!(fold::warming(&later), Some(&oc_config::schema::Warming::Enabled(true)));
    assert_eq!(fold::warming(&[doc(json!({}))]), None);
    // 2.6.4 (#70264): two levels by default.
    assert_eq!(fold::subagent_depth(&entries), 2);
}

#[test]
fn provider_fold_merges_settings_and_headers() {
    let entries = vec![
        doc(json!({ "providers": { "p": {
            "name": "A", "settings": { "nested": { "a": 1, "b": 1 }, "timeout": 5 }, "headers": { "X-Key": "1", "Keep": "k" },
            "models": { "m": { "name": "M", "variants": [{ "id": "high", "settings": { "e": 1 } }], "limit": { "context": 10 } } },
        }}})),
        doc(json!({ "providers": { "p": {
            "settings": { "nested": { "b": 2 } }, "headers": { "x-key": "2" },
            "models": { "m": { "cost": { "input": 1, "output": 2 }, "variants": [{ "id": "high", "settings": { "f": 2 } }, { "id": "low" }], "limit": { "output": 5 } } },
        }}})),
    ];
    let providers = fold::providers(&entries);
    assert_eq!(serde_json::to_value(&providers["p"]).unwrap(), json!({
        "name": "A",
        "settings": { "timeout": 5, "nested": { "a": 1, "b": 2 } },
        "headers": { "x-key": "2", "Keep": "k" },
        "models": { "m": {
            "name": "M",
            "variants": [{ "id": "high", "settings": { "e": 1, "f": 2 } }, { "id": "low" }],
            "cost": [{ "input": 1, "output": 2, "cache": { "read": 0, "write": 0 } }],
            "limit": { "context": 10, "output": 5 },
        }},
    }));
}

#[test]
fn update_shell_preserves_comments() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let file = update_shell(&global, Some("/bin/zsh")).unwrap();
    assert_eq!(file, global.join("opencode.jsonc"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\n  \"shell\": \"/bin/zsh\"\n}\n");
    std::fs::write(global.join("opencode.json"), "{\n  // keep me\n  \"shell\": \"a\",\n  \"username\": \"u\"\n}").unwrap();
    let file = update_shell(&global, None).unwrap();
    assert_eq!(file, global.join("opencode.jsonc"));
    std::fs::remove_file(global.join("opencode.jsonc")).unwrap();
    let file = update_shell(&global, Some("b")).unwrap();
    assert_eq!(file, global.join("opencode.json"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\n  // keep me\n  \"shell\": \"b\",\n  \"username\": \"u\"\n}\n");
    // jsonc-parser removes everything between `{` and the next property, comments included.
    update_shell(&global, None).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\n  \"username\": \"u\"\n}\n");
}

fn title_model(model: Option<&str>) -> Patch {
    agent_models(&[("title", model)])
}

fn agent_models(agents: &[(&str, Option<&str>)]) -> Patch {
    Patch { agents: agents.iter().map(|(id, model)| (id.to_string(), Some(model.map(str::to_string)))).collect(), ..Default::default() }
}

fn read_json(path: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(path).unwrap();
    let (value, errors) = oc_config::jsonc_edit::parse(&text, oc_config::jsonc_edit::ParseOptions { allow_trailing_comma: true, ..Default::default() });
    assert!(errors.is_empty(), "{text}");
    value.unwrap()
}

/// `server/test/config.test.ts` (2.5.1 #69420): "updates and clears subagent models independently while preserving
/// sibling fields and legacy overrides".
#[test]
fn update_sets_and_clears_subagent_models_independently() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let config = global.join("opencode.jsonc");
    std::fs::write(
        &config,
        "{\n  // keep this comment\n  \"model\": \"provider/model\",\n  \"agent\": {\n    \"explore\": { \"model\": \"legacy/fast\" }\n  },\n  \"agents\": {\n    \"reviewer\": {\n      \"mode\": \"subagent\",\n      \"description\": \"Review changes\"\n    }\n  }\n}\n",
    )
    .unwrap();
    update(&global, &agent_models(&[("general", Some("openai/gpt-5#high")), ("reviewer", Some("anthropic/claude-sonnet-4-6"))])).unwrap();
    let parsed = read_json(&config);
    // A native block keeps `model#variant` as written; normalizing splits it.
    assert_eq!(parsed["agents"]["general"]["model"], "openai/gpt-5#high");
    assert_eq!(parsed["agents"]["reviewer"], json!({ "mode": "subagent", "description": "Review changes", "model": "anthropic/claude-sonnet-4-6" }));
    assert_eq!(parsed["agent"]["explore"]["model"], "legacy/fast");

    update(&global, &agent_models(&[("explore", None), ("reviewer", None)])).unwrap();
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("// keep this comment"), "{text}");
    assert!(!text.contains("\"legacy/fast\""), "{text}");
    let parsed = read_json(&config);
    // The emptied V1 `agent` block goes; no native `explore` is made.
    assert_eq!(
        parsed,
        json!({ "model": "provider/model", "agents": { "reviewer": { "mode": "subagent", "description": "Review changes" }, "general": { "model": "openai/gpt-5#high" } } })
    );
}

/// "preserves V1 agent and mode sibling fields when setting or clearing their model".
#[test]
fn update_edits_v1_agent_and_mode_blocks_in_place() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let config = global.join("opencode.jsonc");
    std::fs::write(
        &config,
        "{\n  \"agent\": {\n    \"reviewer\": {\n      \"mode\": \"subagent\",\n      \"description\": \"Strict code reviewer\",\n      \"prompt\": \"Check edge cases\",\n      \"model\": \"legacy/old\"\n    },\n    \"explore\": {\n      \"prompt\": \"Stay concise\",\n      \"model\": \"legacy/fast\"\n    }\n  },\n  \"mode\": {\n    \"audit\": {\n      \"prompt\": \"Audit security\",\n      \"model\": \"legacy/audit\"\n    }\n  }\n}\n",
    )
    .unwrap();
    update(&global, &agent_models(&[("reviewer", Some("anthropic/claude-sonnet-4-6#high")), ("explore", None), ("audit", Some("openai/gpt-5"))])).unwrap();
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(!text.contains("\"agents\""), "{text}");
    assert!(text.contains("\"variant\": \"high\""), "{text}");
    assert_eq!(
        read_json(&config),
        json!({
            "agent": {
                "reviewer": { "mode": "subagent", "description": "Strict code reviewer", "prompt": "Check edge cases", "model": "anthropic/claude-sonnet-4-6", "variant": "high" },
                "explore": { "prompt": "Stay concise" },
            },
            "mode": { "audit": { "prompt": "Audit security", "model": "openai/gpt-5" } },
        })
    );
    // The normalized agents keep their siblings.
    let normalized = oc_config::normalize(&read_json(&config));
    let info = Info::from_value(normalized.encoded().unwrap()).unwrap();
    let info = serde_json::to_value(&info).unwrap();
    assert_eq!(info["agents"]["reviewer"]["model"], json!({ "providerID": "anthropic", "model": "claude-sonnet-4-6", "variant": "high" }));
    assert_eq!(info["agents"]["reviewer"]["system"], "Check edge cases");
    assert_eq!(info["agents"]["audit"]["mode"], "primary");
    assert_eq!(info["agents"]["explore"]["system"], "Stay concise");
    assert!(info["agents"]["explore"].get("model").is_none());

    update(&global, &agent_models(&[("reviewer", None)])).unwrap();
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(!text.contains("\"agents\""), "{text}");
    assert!(!text.contains("\"variant\""), "{text}");
    assert_eq!(
        read_json(&config)["agent"]["reviewer"],
        json!({ "mode": "subagent", "description": "Strict code reviewer", "prompt": "Check edge cases" })
    );
}

/// "prunes agents block back to pristine file when a newly set subagent model is cleared".
#[test]
fn clearing_a_new_subagent_model_prunes_the_agents_block() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let config = global.join("opencode.jsonc");
    let pristine = "{\n  // keep comment\n  \"model\": \"provider/model\"\n}\n";
    std::fs::write(&config, pristine).unwrap();
    update(&global, &agent_models(&[("explore", Some("anthropic/claude-haiku-4-5#low"))])).unwrap();
    update(&global, &agent_models(&[("explore", None)])).unwrap();
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("// keep comment"), "{text}");
    assert!(!text.contains("\"agents\""), "{text}");
}

/// A cleared model keeps an empty native block while a V1 block beside it still names one; a V1 variant goes when
/// a model without one replaces it.
#[test]
fn clearing_beside_a_v1_model_keeps_the_native_block() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let config = global.join("opencode.jsonc");
    std::fs::write(&config, "{ \"agent\": { \"x\": { \"model\": \"a/b\" } }, \"agents\": { \"x\": { \"model\": \"c/d\" } } }").unwrap();
    update(&global, &agent_models(&[("x", None)])).unwrap();
    assert_eq!(read_json(&config), json!({ "agent": { "x": { "model": "a/b" } }, "agents": { "x": {} } }));
    std::fs::write(&config, "{ \"mode\": { \"x\": { \"model\": \"a/b\", \"variant\": \"low\" } }, \"agent\": { \"x\": { \"model\": \"e/f\" } } }").unwrap();
    update(&global, &agent_models(&[("x", Some("c/d"))])).unwrap();
    assert_eq!(read_json(&config), json!({ "mode": { "x": { "model": "c/d" } }, "agent": { "x": { "model": "e/f" } } }));
    update(&global, &agent_models(&[("x", None)])).unwrap();
    assert_eq!(read_json(&config), json!({}));
}

/// `config.test.ts` (2.5.1 #69209, #68325): "sets and clears the global mcp_apps flag without replacing unrelated
/// JSONC", and `env_secrets` the same way.
#[test]
fn update_sets_and_clears_the_mcp_apps_and_env_secrets_flags() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let config = global.join("opencode.jsonc");
    std::fs::write(&config, "{\n  // keep this comment\n  \"experimental\": { \"subagent_depth\": 2 }\n}\n").unwrap();
    for (mcp_apps, env_secrets) in [(Some(true), None), (Some(false), Some(true))] {
        update(&global, &Patch { mcp_apps: Some(mcp_apps), env_secrets: env_secrets.map(Some), ..Default::default() }).unwrap();
        assert!(std::fs::read_to_string(&config).unwrap().contains("// keep this comment"));
    }
    assert_eq!(read_json(&config)["experimental"], json!({ "subagent_depth": 2, "mcp_apps": false, "env_secrets": true }));
    update(&global, &Patch { mcp_apps: Some(None), env_secrets: Some(None), ..Default::default() }).unwrap();
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(!text.contains("mcp_apps") && !text.contains("env_secrets"), "{text}");
    assert_eq!(read_json(&config)["experimental"], json!({ "subagent_depth": 2 }));
}

/// `config.test.ts` (2.4.5, #67747): "updates and clears the global title agent model without replacing unrelated
/// JSONC"; an absent `shell` leaves it alone.
#[test]
fn update_sets_and_clears_the_title_model() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let config = global.join("opencode.jsonc");
    std::fs::write(&config, "{\n  // keep this comment\n  \"model\": \"provider/model\",\n  \"shell\": \"zsh\"\n}\n").unwrap();
    assert_eq!(update(&global, &title_model(Some("anthropic/claude-haiku-5-5"))).unwrap(), config);
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("// keep this comment"), "{text}");
    assert!(text.contains("\"model\": \"provider/model\""), "{text}");
    assert!(text.contains("\"shell\": \"zsh\""), "{text}");
    let parsed: serde_json::Value = serde_json::from_str(&text.replace("  // keep this comment\n", "")).unwrap();
    assert_eq!(parsed["agents"]["title"]["model"], "anthropic/claude-haiku-5-5");
    update(&global, &title_model(None)).unwrap();
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("// keep this comment"), "{text}");
    assert!(text.contains("\"model\": \"provider/model\""), "{text}");
    assert!(!text.contains("\"agents\""), "{text}");
}

/// "preserves sibling title fields and other agents when clearing agents.title.model".
#[test]
fn clearing_the_title_model_keeps_its_siblings() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let config = global.join("opencode.jsonc");
    std::fs::write(
        &config,
        "{\n  \"agents\": {\n    \"build\": { \"model\": \"openai/gpt-5\" },\n    \"title\": {\n      \"model\": \"anthropic/claude-haiku-5-5\",\n      \"system\": \"Keep it short\"\n    }\n  }\n}\n",
    )
    .unwrap();
    update(&global, &title_model(None)).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    assert_eq!(parsed, json!({ "agents": { "build": { "model": "openai/gpt-5" }, "title": { "system": "Keep it short" } } }));
}

/// "overrides legacy small_model with an empty native title entry when cleared to automatic": `small_model` stays,
/// and an empty `agents.title` overrides it.
#[test]
fn clearing_the_title_model_over_a_legacy_small_model_leaves_an_empty_title() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let config = global.join("opencode.jsonc");
    std::fs::write(&config, "{\n  \"small_model\": \"legacy/small\"\n}\n").unwrap();
    update(&global, &title_model(None)).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    assert_eq!(parsed, json!({ "small_model": "legacy/small", "agents": { "title": {} } }));
    // With no title model anywhere, clearing changes nothing.
    std::fs::write(&config, "{\n  \"model\": \"a/b\"\n}\n").unwrap();
    update(&global, &title_model(None)).unwrap();
    assert_eq!(std::fs::read_to_string(&config).unwrap(), "{\n  \"model\": \"a/b\"\n}\n");
}

#[test]
fn entries_serialize_like_the_http_api() {
    let entries = vec![
        Entry::Document { integration: None, path: Some("/a/opencode.json".into()), info: Info::from_value(&json!({ "model": "a/b#c", "shell": "x" })).unwrap(), wellknown: None },
        Entry::Directory { path: "/a/.opencode".into() },
    ];
    assert_eq!(
        serde_json::to_string(&entries).unwrap(),
        r#"[{"type":"document","path":"/a/opencode.json","info":{"shell":"x","model":{"providerID":"a","model":"b","variant":"c"}}},{"type":"directory","path":"/a/.opencode"}]"#
    );
    let back: Vec<Entry> = serde_json::from_str(&serde_json::to_string(&entries).unwrap()).unwrap();
    assert_eq!(back, entries);
}

// Ports of `packages/core/test/config/overlay.test.ts` (2.4.5) that concern loading: the project overlay dir
// `<config>/project/<project-id>/` is read like an extra `.opencode` dir that ranks above the repo's own.

fn overlay_loader(tmp: &Tmp, directory: &Path, global: &Path, project: &str, options: Options) -> Loader {
    let mut l = loader(tmp, directory, global, options);
    l.project_id = Some(project.to_string());
    l
}

#[test]
fn project_overlay_loads_above_the_repo_and_only_for_its_project() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let repo = tmp.mkdir("repo");
    tmp.write("global/opencode.json", r#"{"$schema":"global","experimental":{"project_overlay":true}}"#);
    tmp.write("repo/.opencode/opencode.json", r#"{"$schema":"repo-dot"}"#);
    tmp.write("global/project/prj_one/opencode.json", r#"{"$schema":"overlay"}"#);
    let options = Options { content: Some(r#"{"$schema":"content"}"#.into()), ..Default::default() };

    let (sources, entries, inputs) =
        block_on(overlay_loader(&tmp, &repo, &global, "prj_one", options.clone()).entries_with_inputs()).unwrap();
    let rendered: Vec<String> = entries.iter().filter(|e| in_fixture(&tmp, e)).map(schema_or_path).collect();
    let overlay = global.join("project").join("prj_one");
    let s = |p: &Path| p.to_string_lossy().to_string();
    assert_eq!(rendered, vec![
        "global".to_string(),
        s(&global),
        "repo-dot".into(),
        s(&repo.join(".opencode")),
        "overlay".into(),
        s(&overlay),
        "content".into(),
    ]);
    assert_eq!(sources.project.last(), Some(&ProjectRoot { path: overlay.clone(), present: true }));
    assert!(inputs.contains(&overlay.join("opencode.json")));

    // Another project reads none of it.
    let (sources, entries) =
        block_on(overlay_loader(&tmp, &repo, &global, "prj_two", options).entries()).unwrap();
    assert!(!entries.iter().map(schema_or_path).any(|s| s == "overlay"));
    assert!(sources.project.iter().all(|r| r.path != overlay));
}

#[test]
fn project_overlay_stays_out_when_the_flag_is_off() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let repo = tmp.mkdir("repo");
    tmp.write("global/opencode.json", r#"{"experimental":{"project_overlay":true}}"#);
    tmp.write("repo/.opencode/opencode.json", r#"{"experimental":{"project_overlay":false}}"#);
    // The overlay cannot turn itself on: the flag resolves without it.
    tmp.write("global/project/prj_one/opencode.json", r#"{"$schema":"overlay","experimental":{"project_overlay":true}}"#);
    let (sources, entries) =
        block_on(overlay_loader(&tmp, &repo, &global, "prj_one", Options::default()).entries()).unwrap();
    assert!(!entries.iter().map(schema_or_path).any(|s| s == "overlay"));
    assert!(sources.project.iter().all(|r| !r.path.starts_with(global.join("project"))));
}

#[test]
fn project_overlay_is_watched_before_it_exists_and_skips_the_global_project() {
    let tmp = Tmp::new();
    let global = tmp.mkdir("global");
    let repo = tmp.mkdir("repo");
    tmp.write("global/opencode.json", r#"{"experimental":{"project_overlay":true}}"#);
    let overlay = global.join("project").join("prj_one");

    let (sources, _, inputs) =
        block_on(overlay_loader(&tmp, &repo, &global, "prj_one", Options::default()).entries_with_inputs()).unwrap();
    assert_eq!(sources.project.last(), Some(&ProjectRoot { path: overlay.clone(), present: false }));
    // Creating it later reloads the config: its files are inputs, and the global config dir's recursive watch
    // covers it.
    assert!(inputs.contains(&overlay.join("opencode.jsonc")));
    assert!(plan(&sources).iter().any(|t| matches!(t, WatchTarget::Directory { path, .. } if path == &global)));

    // Loaded once it is there.
    tmp.write("global/project/prj_one/opencode.json", r#"{"$schema":"later"}"#);
    let (_, entries) =
        block_on(overlay_loader(&tmp, &repo, &global, "prj_one", Options::default()).entries()).unwrap();
    assert!(entries.iter().map(schema_or_path).any(|s| s == "later"));

    for (project, options) in [
        ("global", Options::default()),
        ("prj_one", Options { global: Some(false), ..Default::default() }),
        ("prj_one", Options { project: Some(false), ..Default::default() }),
    ] {
        let (sources, entries) = block_on(overlay_loader(&tmp, &repo, &global, project, options).entries()).unwrap();
        assert!(sources.project.iter().all(|r| !r.path.starts_with(global.join("project"))), "{project}");
        assert!(!entries.iter().map(schema_or_path).any(|s| s == "later"), "{project}");
    }
}

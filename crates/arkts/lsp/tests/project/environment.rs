use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use arkts_lsp::ServerConfig;
use arkts_lsp::project::environment::{ProjectEnvironment, ProjectEnvironmentResolver};
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::protocol;
use arkts_lsp_test_support::sdk_fixture::{PAGE_REL, SdkFixture};
use serde_json::json;

const SOURCE: &str = "import { SelectedContext } from '@ohos.context';\nconst selected: SelectedContext = new SelectedContext();\nselected.";

#[derive(Debug)]
struct Environment {
    root: PathBuf,
    value: ProjectEnvironment,
    error: Option<String>,
    calls: Arc<Mutex<Vec<PathBuf>>>,
}

impl ProjectEnvironmentResolver for Environment {
    fn resolve(&self, root: &Path) -> Result<ProjectEnvironment, String> {
        self.calls.lock().unwrap().push(root.to_path_buf());
        if root != self.root {
            return Err(format!("unexpected project root {}", root.display()));
        }
        match &self.error {
            Some(error) => Err(error.clone()),
            None => Ok(self.value.clone()),
        }
    }
}

fn sdk(member: &str) -> SdkFixture {
    SdkFixture::new()
        .project_file(PAGE_REL, SOURCE)
        .declaration(
            "@ohos.context",
            format!("export class SelectedContext {{ {member}(): void; }}\n"),
        )
}

fn completion_name(item: &serde_json::Value) -> Option<&str> {
    item.get("filterText")
        .or_else(|| item.get("label"))
        .and_then(serde_json::Value::as_str)
}

#[test]
fn initialize_uses_the_clients_project_environment_instead_of_the_startup_sdk() {
    let startup = sdk("fromStartup").materialize().unwrap();
    let selected = sdk("fromSelected").materialize().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let root = selected.project_root.clone();
    let config = ServerConfig::new(
        startup.project_root.clone(),
        startup.sdk_root.clone(),
        startup.cache_root.clone(),
    )
    .with_project_environment_resolver(Arc::new(Environment {
        root: root.clone(),
        value: ProjectEnvironment {
            sdk_root: selected.sdk_root.clone(),
            deveco_root: None,
            cache_root: selected.cache_root.clone(),
        },
        error: None,
        calls: calls.clone(),
    }));
    let (connection, handle) = protocol::spawn_server(config);
    connection
        .sender
        .send(protocol::initialize_request(&selected.project_root))
        .unwrap();
    let initialize = protocol::receive_response(&connection, protocol::INITIALIZE_ID);
    connection.sender.send(protocol::initialized()).unwrap();
    let passed = protocol::await_preload(&connection);
    protocol::await_sdk_warmup(&connection, &passed);
    let uri = path_to_uri(&selected.page_path());
    connection
        .sender
        .send(protocol::did_open(&uri, 1, SOURCE))
        .unwrap();
    connection
        .sender
        .send(protocol::request(
            10,
            "textDocument/completion",
            json!({"textDocument":{"uri":uri},"position":position_at(SOURCE,SOURCE.len())}),
        ))
        .unwrap();
    let answer = protocol::receive_result(&connection, 10);
    protocol::shutdown_session(&connection);
    handle.join().unwrap().unwrap();
    assert!(initialize.response_result.is_ok());
    let items = answer
        .get("items")
        .and_then(serde_json::Value::as_array)
        .unwrap();
    assert!(
        items
            .iter()
            .any(|item| completion_name(item) == Some("fromSelected")),
        "{answer}"
    );
    assert!(
        !items
            .iter()
            .any(|item| completion_name(item) == Some("fromStartup")),
        "{answer}"
    );
    assert_eq!(*calls.lock().unwrap(), [root]);
}

#[test]
fn a_project_environment_error_names_the_selected_root_and_answers_initialize() {
    let selected = sdk("fromSelected").materialize().unwrap();
    let root = selected.project_root.clone();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let config = ServerConfig::new(
        selected.project_root.clone(),
        selected.sdk_root.clone(),
        selected.cache_root.clone(),
    )
    .with_project_environment_resolver(Arc::new(Environment {
        root: root.clone(),
        value: ProjectEnvironment {
            sdk_root: selected.sdk_root.clone(),
            deveco_root: None,
            cache_root: selected.cache_root.clone(),
        },
        error: Some("selected toolchain is unreadable".to_owned()),
        calls: calls.clone(),
    }));
    let (connection, handle) = protocol::spawn_server(config);
    connection
        .sender
        .send(protocol::initialize_request(&selected.project_root))
        .unwrap();
    let response = protocol::receive_response(&connection, protocol::INITIALIZE_ID);
    assert!(handle.join().unwrap().is_err());
    let error = response.response_result.unwrap_err();
    assert!(
        error.message.contains(&root.display().to_string()),
        "{}",
        error.message
    );
    assert!(error.message.contains("selected toolchain is unreadable"));
    assert_eq!(*calls.lock().unwrap(), [root]);
}

#[test]
fn detached_initialize_preserves_the_startup_environment() {
    let startup = sdk("fromStartup").materialize().unwrap();
    let loose = tempfile::tempdir().unwrap();
    let root = startup.project_root.clone();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let config = ServerConfig::new(
        root.clone(),
        startup.sdk_root.clone(),
        startup.cache_root.clone(),
    )
    .with_project_environment_resolver(Arc::new(Environment {
        root: root.clone(),
        value: ProjectEnvironment {
            sdk_root: startup.sdk_root.clone(),
            deveco_root: None,
            cache_root: startup.cache_root.clone(),
        },
        error: None,
        calls: calls.clone(),
    }));
    let (connection, handle) = protocol::spawn_server(config);
    connection
        .sender
        .send(protocol::initialize_request(loose.path()))
        .unwrap();
    let initialize = protocol::receive_response(&connection, protocol::INITIALIZE_ID);
    assert!(initialize.response_result.is_ok());
    connection.sender.send(protocol::initialized()).unwrap();
    protocol::shutdown_session(&connection);
    handle.join().unwrap().unwrap();
    assert_eq!(*calls.lock().unwrap(), [root]);
}

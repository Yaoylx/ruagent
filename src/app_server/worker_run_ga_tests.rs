//! T8 of the GenericAgent checkout decoupling (plan §7.3): the protocol
//! `worker/run` entry — which cannot carry a cwd (`WorkerRunParams` is
//! `deny_unknown_fields`) — dispatches GenericAgent into its own task
//! directory, never into any checkout. Driven through a real `Server`
//! and the production `serve_conn` loop with the scripted ACP peer as
//! the wire endpoint; waits are only for the one `admin/finished` event
//! the test's own request causally guarantees, never polling.

use super::rpc_harness::Rpc;
use crate::project::{ProjectIdentity, RuagentPaths};
use crate::protocol::PROTOCOL_VERSION;
use crate::worker::CheckoutMode;
use crate::worker::tests::order_tests::{GA_BROWSER_RESOURCE, UNIVERSAL_ACP_JS};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

/// A private home and project: the config carries the GenericAgent
/// profile of the scripted peer; removed on drop.
struct Home {
    directory: PathBuf,
    project_root: PathBuf,
    paths: RuagentPaths,
    project: ProjectIdentity,
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

impl Home {
    fn new(label: &str) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "ruagent-worker-run-ga-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        let directory = std::fs::canonicalize(&directory).unwrap();
        let home = directory.join("home");
        let project_root = directory.join("project");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&project_root).unwrap();
        let project_root = std::fs::canonicalize(&project_root).unwrap();
        // The scripted peer: the universal fake ACP agent behind the GA
        // wrapper, exactly like the order tests — the receipt artifacts
        // live in a private native directory, never in the project.
        let adapter = directory.join("universal-acp.js");
        std::fs::write(&adapter, UNIVERSAL_ACP_JS).unwrap();
        let native = directory.join("ga-native");
        std::fs::create_dir(&native).unwrap();
        let wrapper = directory.join("generic-acp");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nexport FAKE_GA_NATIVE_CWD={}\nexport FAKE_ACP_KIND=generic\nexec {} {}\n",
                native.to_string_lossy(),
                crate::worker::tests::checkout_dispatch::node_path().to_string_lossy(),
                adapter.to_string_lossy(),
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(
            home.join("config.toml"),
            format!(
                "defaultProvider = \"local\"\ndefaultModel = \"first\"\n\
                 [providers.local]\nbaseUrl = \"http://127.0.0.1:1/v1\"\n\
                 api = \"responses\"\napiKey = \"ut-no-network\"\n\
                 [[providers.local.models]]\nid = \"first\"\nname = \"First\"\n\
                 contextWindow = 110000\nmaxInputTokens = 100000\nmaxOutputTokens = 10000\n\
                 \n[workers]\ndefaultProfile = \"generic\"\n\
                 \n[workers.profiles.generic]\nbackend = \"generic_agent\"\n\
                 command = \"{}\"\nlaunchDirectory = \"{}\"\n\
                 browserResource = \"{}\"\n",
                wrapper.to_string_lossy(),
                native.to_string_lossy(),
                GA_BROWSER_RESOURCE,
            ),
        )
        .unwrap();
        let paths = RuagentPaths::from_root_for_test(home);
        let project = ProjectIdentity::from_recorded_root(&project_root, false).unwrap();
        Home {
            directory,
            project_root,
            paths,
            project,
        }
    }

    /// A cleanly stopped session written by this build's kernel.
    fn session(&self, title: &str) -> String {
        let (metadata, guard) = crate::session::create(
            &self.paths,
            &self.project,
            &self.project_root,
            "local/first",
            title,
            &uuid::Uuid::new_v4().to_string(),
            None,
        )
        .unwrap();
        guard.stop().unwrap();
        metadata.id
    }
}

#[tokio::test]
async fn worker_run_dispatches_generic_agent_into_its_task_directory() {
    let home = Home::new("protocol");
    let session_id = home.session("ga-run");
    let server = Arc::new(super::server::Server::new(home.paths.clone()));
    let mut rpc = Rpc::connect(server.clone());
    rpc.request(
        "initialize",
        json!({"clientInfo":{"name":"worker-run-ga-test","version":"1"},"protocolVersion":PROTOCOL_VERSION}),
    )
    .await
    .unwrap();
    rpc.request(
        "session/open",
        json!({"projectKey": home.project.key, "sessionId": session_id}),
    )
    .await
    .unwrap();
    rpc.request("session/attach", json!({"sessionId": session_id}))
        .await
        .unwrap();
    // The protocol shape carries no cwd at all — the parameters are
    // exactly the four fields `WorkerRunParams` accepts.
    rpc.request(
        "worker/run",
        json!({
            "sessionId": session_id,
            "profile": "generic",
            "taskId": "proto-ga",
            "prompt": "do the assignment",
        }),
    )
    .await
    .expect("worker/run is admitted");
    let finished = rpc
        .await_notification("session/event", |params| {
            params["sessionId"] == session_id && params["kind"] == "admin/finished"
        })
        .await
        .expect("the run's own terminal event arrives");
    // The wire shape is serde's tag/content: `kind` beside a `payload`
    // carrying the variant fields (`outcome` with its own `result`/`output`).
    assert_eq!(
        finished["payload"]["outcome"]["result"],
        json!("ok"),
        "the GA run finished ok: {finished}"
    );
    let output: Value = serde_json::from_str(
        finished["payload"]["outcome"]["output"]
            .as_str()
            .expect("the output is the tool result string"),
    )
    .expect("the tool result parses");
    let store = crate::worker::task::WorkTaskStore::open(
        &home.paths,
        home.project.clone(),
        Some(session_id.clone()),
    )
    .unwrap();
    let artifacts = store
        .artifact_directory("proto-ga")
        .expect("the artifact directory computes");
    assert_eq!(
        output["generic"]["artifact_directory"],
        json!(artifacts.to_string_lossy().into_owned()),
        "the artifact directory is the task's own: {output}"
    );
    assert!(artifacts.is_dir(), "the artifact directory was created");
    let record = store
        .load("proto-ga")
        .expect("the record loads")
        .expect("the record exists");
    assert_eq!(
        record.checkout.mode,
        CheckoutMode::TaskDirectory,
        "the protocol-dispatched task occupies no checkout"
    );
    assert!(
        !home
            .paths
            .project_dir(&home.project)
            .join("direct-worker.json")
            .exists(),
        "no checkout marker was ever written"
    );
    rpc.close_process().await.unwrap();
}

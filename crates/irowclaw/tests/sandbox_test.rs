//! Boots the real guest in the bubblewrap sandbox and lets it try to get out.
#![cfg(target_os = "linux")]

use common::bubblewrap::BubblewrapManager;
use common::config::HostSandboxConfig;
use common::firecracker::{VmConfig, VmInstance, VmManager};
use common::proto::ironclaw::{
    message_envelope::Payload, AuthChallenge, MessageEnvelope, ToolCallResponse, UserMessage,
};
use serde_json::{json, Value};
use std::path::Path;

fn envelope(payload: Payload) -> MessageEnvelope {
    MessageEnvelope {
        user_id: "nora".to_string(),
        session_id: "session".to_string(),
        msg_id: 1,
        timestamp_ms: 1,
        cap_token: "token".to_string(),
        payload: Some(payload),
    }
}

async fn boot(manager: &BubblewrapManager, root: &Path) -> VmInstance {
    let agent = root.join("nora");
    std::fs::create_dir_all(&agent).expect("agent dir");
    let mut vm = manager
        .start_vm(VmConfig {
            user_id: "nora".to_string(),
            brain_path: agent.join("brain.ext4"),
            allowed_domains: Vec::new(),
        })
        .await
        .expect("sandbox starts");
    let challenge = AuthChallenge {
        cap_token: "token".to_string(),
        allowed_tools: vec!["bash".to_string()],
        execution_mode: "guest_tools".to_string(),
        ..Default::default()
    };
    vm.transport
        .send(envelope(Payload::AuthChallenge(challenge)))
        .await
        .expect("challenge");
    let ack = vm.transport.recv().await.expect("recv").expect("ack");
    assert!(matches!(ack.payload, Some(Payload::AuthAck(_))));
    vm
}

/// Play the host's planner: have the guest run `command`, return its output.
async fn bash(vm: &mut VmInstance, command: &str) -> String {
    vm.transport
        .send(envelope(Payload::UserMessage(UserMessage {
            text: "go".to_string(),
        })))
        .await
        .expect("message");
    loop {
        let message = vm.transport.recv().await.expect("recv").expect("guest");
        let Some(Payload::ToolCallRequest(request)) = message.payload else {
            continue;
        };
        assert_eq!(request.tool, "host_plan");
        let asked: Value = serde_json::from_str(&request.input).expect("plan request");
        let ran = asked["observations"].as_array().and_then(|all| all.last());
        let plan = match ran {
            None => json!({"action": "tool", "tool": "bash", "input": command}),
            Some(_) => json!({"action": "answer", "text": "done"}),
        };
        vm.transport
            .send(envelope(Payload::ToolCallResponse(ToolCallResponse {
                call_id: request.call_id,
                ok: true,
                output: plan.to_string(),
            })))
            .await
            .expect("plan");
        if let Some(ran) = ran {
            // The reply to the user ends the turn.
            vm.transport.recv().await.expect("recv").expect("reply");
            return ran["output"].as_str().expect("output").to_string();
        }
    }
}

#[tokio::test]
async fn the_guest_works_and_cannot_reach_the_host() {
    let dir = tempfile::tempdir().expect("dir");
    let secret = dir.path().join("host-secret");
    std::fs::write(&secret, "outside").expect("secret");
    let host = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let port = host.local_addr().expect("address").port();
    let config = HostSandboxConfig {
        guest_bin: Some(env!("CARGO_BIN_EXE_irowclaw").into()),
        ..Default::default()
    };
    let manager = match BubblewrapManager::new(&config, dir.path().join("none.toml")) {
        Ok(manager) => manager,
        Err(err) => {
            eprintln!("SKIPPED, no sandbox on this computer: {err}");
            return;
        }
    };

    let mut vm = boot(&manager, dir.path()).await;
    assert!(manager.is_vm_running("nora").await.expect("status"));
    let output = bash(
        &mut vm,
        &format!(
            "echo kept > note; \
             cat {secret} 2>/dev/null; ls -A /home /root 2>/dev/null; \
             (echo > /dev/tcp/127.0.0.1/{port}) 2>/dev/null && echo REACHED-NETWORK; \
             touch /usr/x /etc/x /x 2>/dev/null && echo WROTE-OUTSIDE; \
             env | grep -c '^CARGO'; ls -d /proc/[0-9]* | wc -l; \
             grep -c : /proc/net/dev; echo finished",
            secret = secret.display(),
        ),
    )
    .await;
    assert!(output.contains("finished"), "{output}");
    for leak in ["outside", "REACHED-NETWORK", "WROTE-OUTSIDE"] {
        assert!(!output.contains(leak), "{leak}: {output}");
    }
    let counts = output
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .collect::<Vec<_>>();
    assert_eq!(counts[0], 0, "host environment is visible: {output}");
    assert!(counts[1] < 12, "host processes are visible: {output}");
    assert_eq!(counts[2], 1, "only loopback may exist: {output}");

    // Files survive a restart, commands left running do not.
    let marker = format!("7{port}");
    bash(&mut vm, &format!("sleep {marker} >/dev/null 2>&1 &")).await;
    let running = || {
        let list = std::process::Command::new("ps")
            .args(["-eo", "args"])
            .output()
            .expect("ps");
        String::from_utf8_lossy(&list.stdout).contains(&format!("sleep {marker}"))
    };
    assert!(running());
    manager.stop_vm("nora").await.expect("stop");
    assert!(!manager.is_vm_running("nora").await.expect("status"));
    for _ in 0..50 {
        if !running() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!running(), "a background command outlived the sandbox");
    let mut vm = boot(&manager, dir.path()).await;
    assert!(bash(&mut vm, "cat note").await.contains("kept"));
    manager.stop_all().await.expect("stop all");
}

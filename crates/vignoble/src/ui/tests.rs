use super::{
    http::percent_encode_query_component,
    state::{truncate_diff_utf8, MAX_DIFF_BYTES},
    *,
};
use crate::agent_state::tests::{init_repo, run_git};
use cli_core::{
    config::PathExpandContext,
    parcelle::{
        default_parcelles_toml_path, load_registered_parcelles, upsert_parcelle_in_toml_file,
        ParcelleConfig,
    },
    version::API_VERSION,
};
use git_core::{worktree::list_worktrees, GitRunner};
use saisonnier::tmux;
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::Arc,
    thread,
};
use tempfile::tempdir;

fn http_call(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let body_bytes = body
        .map(|b| serde_json::to_vec(b).unwrap())
        .unwrap_or_default();
    let mut raw_req = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: {}\r\n",
        method,
        path,
        port,
        body_bytes.len()
    );
    if let Some(t) = token {
        raw_req.push_str(&format!("X-Vignoble-Token: {}\r\n", t));
    }
    if !body_bytes.is_empty() {
        raw_req.push_str("Content-Type: application/json\r\n");
    }
    raw_req.push_str("\r\n");
    stream.write_all(raw_req.as_bytes()).unwrap();
    if !body_bytes.is_empty() {
        stream.write_all(&body_bytes).unwrap();
    }
    stream.flush().unwrap();

    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    let (headers, resp_body) = resp.split_once("\r\n\r\n").unwrap();
    let status_line = headers.lines().next().unwrap();
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status_code, resp_body.to_string())
}

#[test]
fn test_tmux_spawn_or_reuse_args_always_spawns_detached_new_session() {
    let workdir = std::path::Path::new("/wt/syrah");
    let cmd = "'/usr/local/bin/vignoble' saisonnier exec --resume 'run-123'";
    let session = tmux::run_session_name("run-123");

    let args = tmux::tmux_spawn_or_reuse_args(&session, workdir, cmd);
    assert_eq!(
        args,
        vec![
            "new-session",
            "-d",
            "-s",
            "saisonnier-run-123",
            "-c",
            "/wt/syrah",
            cmd,
        ]
    );
}

#[test]
fn test_truncate_diff_utf8_respects_multibyte_boundaries() {
    // Place a 4-byte emoji ('🍇', 0xF0 0x9F 0x8D 0x87) across byte offset 200_000.
    let mut diff = "a".repeat(199_999);
    diff.push('🍇');
    diff.push_str("trailing");

    truncate_diff_utf8(&mut diff, MAX_DIFF_BYTES);
    assert!(diff.starts_with(&"a".repeat(199_999)));
    assert!(!diff.contains('🍇'));
    assert!(diff.ends_with("... (diff truncated at 200 KB) ..."));
}

#[test]
fn test_ui_server_lifecycle_tasks_review_and_resume() {
    std::env::remove_var("VIGNOBLE_SAISONNIER");
    let tmp = tempdir().unwrap();
    let repo_dir = tmp.path().join("my-repo");
    init_repo(&repo_dir);

    let resume_marker = tmp.path().join("resumed.txt");
    let cfg = format!(
        r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = '''
echo "ran $SAISONNIER_PROMPT" >> README.md
git add README.md
git commit -q -m "Worker commit"
printf 'Worker summary header:\n- Added README update\n- Committed on branch\n'
'''
resume = "printf '%s|%s|%s|%s|%s\n' '{{cep}}' '{{branch}}' \"$SAISONNIER_SESSION_PATH\" \"$SAISONNIER_SESSION_ID\" \"${{SAISONNIER_MODEL:-none}}\" > '{}'"
"#,
        resume_marker.display()
    );
    fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();

    let fake_bin_dir = tmp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin_dir).unwrap();
    let tmux_args_log = tmp.path().join("tmux-args.txt");
    let fake_tmux = fake_bin_dir.join("tmux");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let fake_tmux_script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"-V\" ]; then echo 'tmux 3.4'; exit 0; fi\nif [ \"$1\" = \"-L\" ]; then shift 2; fi\ncase \"$1\" in\n  has-session) exit 1 ;;\n  list-sessions|set-option|bind-key) exit 0 ;;\nesac\nprintf '%s\\n' \"$@\" > '{}'\nfor last; do :; done\nexec /bin/sh -c \"$last\"\n",
            tmux_args_log.display()
        );
        fs::write(&fake_tmux, fake_tmux_script).unwrap();
        let mut perms = fs::metadata(&fake_tmux).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_tmux, perms).unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut state = ServerState::new(
        repo_dir.clone(),
        false,
        "test-secret-token".to_string(),
        port,
    );
    #[cfg(unix)]
    {
        state.tmux_program = fake_tmux;
    }
    let server_state = Arc::new(state);

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = handle_connection(stream, &server_state);
        }
    });

    // 1. Static HTML, CSS, and JS bundle load without a token and include foldable summary card UI.
    let (code, html) = http_call(port, "GET", "/", None, None);
    assert_eq!(code, 200);
    assert!(html.contains("<div id=\"root\"></div>"));
    let (js_code, js_bundle) = http_call(port, "GET", "/app.js", None, None);
    assert_eq!(js_code, 200);
    assert!(js_bundle.contains("summary-toggle"));
    assert!(js_bundle.contains("summary-body"));
    assert!(js_bundle.contains("detail-title-edit-form"));
    assert!(js_bundle.contains("Optional short title (defaults to first line of prompt)"));
    assert!(js_bundle.contains("Open PR #"));
    assert!(js_bundle.contains("inline-link"));
    assert!(js_bundle.contains("mobile-back-btn"));
    assert!(js_bundle.contains("mobile-pane-"));
    assert!(js_bundle.contains("label-autocomplete-menu"));
    assert!(js_bundle.contains("group-clean-btn"));
    assert!(js_bundle.contains("wt-run-link"));
    assert!(js_bundle.contains("Inspect run "));
    assert!(js_bundle.contains("sidebar-loading"));
    assert!(js_bundle.contains("Fetching active workers, queued tasks, and recent runs"));
    assert!(js_bundle.contains("Hold & Release Cep"));
    assert!(js_bundle.contains("log-subagent-block"));
    assert!(js_bundle.contains("log-subagent-summary"));
    assert!(js_bundle.contains("log-subagent-body"));
    assert!(js_bundle.contains("All Turns (Cumulative)"));
    assert!(js_bundle.contains("Queued Follow-up"));
    assert!(js_bundle.contains("turn-selector-bar"));
    assert!(js_bundle.contains("turn-selector-pill"));
    assert!(js_bundle.contains("turn-count-badge"));
    assert!(js_bundle.contains("followup-badge"));
    assert!(js_bundle.contains("pending-followup-banner"));
    assert!(js_bundle.contains("Follow-up needs fix"));
    assert!(js_bundle.contains("Follow-up held"));
    assert!(js_bundle.contains("Follow-up queued"));
    assert!(js_bundle.contains("--turn "));
    assert!(js_bundle.contains("parcelle-picker"));
    assert!(js_bundle.contains("parcelle-pivot-toggle"));
    assert!(js_bundle.contains("derived from directory name"));
    assert!(js_bundle.contains("host-panel"));
    assert!(js_bundle.contains("host-panel-row"));
    assert!(js_bundle.contains("host-reachability-badge"));
    assert!(js_bundle.contains("host-update-btn"));
    assert!(js_bundle.contains("host-update-feedback"));
    assert!(js_bundle.contains("/api/hosts/"));
    assert!(js_bundle.contains("Update host "));
    assert!(js_bundle.contains("Updating"));
    assert!(!js_bundle.contains("version-drift-banner"));
    let (css_code, css_bundle) = http_call(port, "GET", "/app.css", None, None);
    assert_eq!(css_code, 200);
    assert!(css_bundle.contains(".summary-toggle"));
    assert!(css_bundle.contains(".detail-title-edit-form"));
    assert!(css_bundle.contains("white-space: pre-wrap"));
    assert!(css_bundle.contains(".inline-link"));
    assert!(css_bundle.contains(".mobile-back-bar"));
    assert!(css_bundle.contains("@media (max-width: 900px)"));
    assert!(css_bundle.contains(".label-autocomplete-menu"));
    assert!(css_bundle.contains(".group-clean-btn"));
    assert!(css_bundle.contains(".btn-link:disabled"));
    assert!(css_bundle.contains(".wt-run-link"));
    assert!(css_bundle.contains(".sidebar-loading"));
    assert!(css_bundle.contains(".log-subagent-block"));
    assert!(css_bundle.contains(".log-subagent-summary"));
    assert!(css_bundle.contains(".log-subagent-body"));
    assert!(css_bundle.contains(".turn-selector-bar"));
    assert!(css_bundle.contains(".turn-selector-pill"));
    assert!(css_bundle.contains(".turn-count-badge"));
    assert!(css_bundle.contains(".followup-badge"));
    assert!(css_bundle.contains(".pending-followup-banner"));
    assert!(css_bundle.contains(".parcelle-picker"));
    assert!(css_bundle.contains(".parcelle-pivot-toggle"));
    assert!(css_bundle.contains(".parcelle-fallback-hint"));
    assert!(css_bundle.contains(".host-panel"));
    assert!(css_bundle.contains(".host-panel-row"));
    assert!(css_bundle.contains(".host-reachability-badge"));
    assert!(css_bundle.contains(".host-update-btn"));
    assert!(css_bundle.contains(".host-panel-result"));
    assert!(!css_bundle.contains(".version-drift-banner"));

    // 2. Unauthenticated, bad Host, and cross-origin API requests fail with 403.
    let (unauth_code, _) = http_call(port, "GET", "/api/state", None, None);
    assert_eq!(unauth_code, 403);

    let mut bad_host_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    bad_host_stream
        .write_all(
            b"GET /api/state HTTP/1.1\r\nHost: evil.example.com\r\nX-Vignoble-Token: test-secret-token\r\n\r\n",
        )
        .unwrap();
    let mut bad_host_resp = String::new();
    bad_host_stream.read_to_string(&mut bad_host_resp).unwrap();
    assert!(bad_host_resp.starts_with("HTTP/1.1 403"));

    let mut no_host_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    no_host_stream
        .write_all(b"GET /api/state HTTP/1.1\r\nX-Vignoble-Token: test-secret-token\r\n\r\n")
        .unwrap();
    let mut no_host_resp = String::new();
    no_host_stream.read_to_string(&mut no_host_resp).unwrap();
    assert!(no_host_resp.starts_with("HTTP/1.1 403"));

    let mut bad_origin_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    bad_origin_stream
        .write_all(
            format!(
                "POST /api/tick HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example.com\r\nX-Vignoble-Token: test-secret-token\r\nContent-Length: 2\r\n\r\n{{}}",
                port
            )
            .as_bytes(),
        )
        .unwrap();
    let mut bad_origin_resp = String::new();
    bad_origin_stream
        .read_to_string(&mut bad_origin_resp)
        .unwrap();
    assert!(bad_origin_resp.starts_with("HTTP/1.1 403"));

    // Reject oversized Content-Length before allocating the request buffer.
    let mut huge_body_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    huge_body_stream
        .write_all(
            format!(
                "POST /api/tasks HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Vignoble-Token: test-secret-token\r\nContent-Length: 99999999\r\n\r\n",
                port
            )
            .as_bytes(),
        )
        .unwrap();
    let mut huge_body_resp = String::new();
    huge_body_stream
        .read_to_string(&mut huge_body_resp)
        .unwrap();
    assert!(huge_body_resp.starts_with("HTTP/1.1 400"));

    // 3. Reject path traversal in worktree names, then create a valid cep worktree.
    let (bad_wt_code, _) = http_call(
        port,
        "POST",
        "/api/worktrees",
        Some("test-secret-token"),
        Some(&json!({ "name": "../outside" })),
    );
    assert_eq!(bad_wt_code, 400);

    let (wt_code, wt_body) = http_call(
        port,
        "POST",
        "/api/worktrees",
        Some("test-secret-token"),
        Some(&json!({ "name": "syrah" })),
    );
    assert_eq!(wt_code, 200, "body: {}", wt_body);

    // 4. Enqueue two tasks with --no-tick, edit the first, prioritize the second, then delete the second.
    let (enq_code, enq_body) = http_call(
        port,
        "POST",
        "/api/tasks",
        Some("test-secret-token"),
        Some(&json!({
            "prompt": "Initial prompt",
            "branch": "feat/ui-task",
            "no_tick": true
        })),
    );
    assert_eq!(enq_code, 200);
    let enq_json: Value = serde_json::from_str(&enq_body).unwrap();
    let task_id = enq_json["state"]["queued"][0]["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (enq2_code, enq2_body) = http_call(
        port,
        "POST",
        "/api/tasks",
        Some("test-secret-token"),
        Some(&json!({
            "prompt": "Second task to delete",
            "branch": "feat/to-delete",
            "no_tick": true
        })),
    );
    assert_eq!(enq2_code, 200);
    let enq2_json: Value = serde_json::from_str(&enq2_body).unwrap();
    let task2_id = enq2_json["state"]["queued"][1]["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (del_code, del_body) = http_call(
        port,
        "DELETE",
        &format!("/api/tasks/{}", task2_id),
        Some("test-secret-token"),
        None,
    );
    assert_eq!(del_code, 200);
    let del_json: Value = serde_json::from_str(&del_body).unwrap();
    assert_eq!(del_json["state"]["queued"].as_array().unwrap().len(), 1);

    // Reject shell metacharacters in model override.
    let (bad_edit_code, _) = http_call(
        port,
        "PUT",
        &format!("/api/tasks/{}", task_id),
        Some("test-secret-token"),
        Some(&json!({
            "model": "sonnet; touch /tmp/pwn"
        })),
    );
    assert_eq!(bad_edit_code, 400);

    let (edit_code, edit_body) = http_call(
        port,
        "PUT",
        &format!("/api/tasks/{}", task_id),
        Some("test-secret-token"),
        Some(&json!({
            "prompt": "Edited prompt from UI",
            "branch": "feat/ui-edited"
        })),
    );
    assert_eq!(edit_code, 200);
    let edit_json: Value = serde_json::from_str(&edit_body).unwrap();
    assert_eq!(
        edit_json["state"]["queued"][0]["prompt"],
        "Edited prompt from UI"
    );
    assert_eq!(edit_json["state"]["queued"][0]["branch"], "feat/ui-edited");

    // 5. Run tick inline to execute the queued task on syrah.
    let (tick_code, tick_body) = http_call(
        port,
        "POST",
        "/api/tick",
        Some("test-secret-token"),
        Some(&json!({ "inline": true })),
    );
    assert_eq!(tick_code, 200, "tick failed: {}", tick_body);
    let tick_json: Value = serde_json::from_str(&tick_body).unwrap();
    assert_eq!(tick_json["state"]["queued"].as_array().unwrap().len(), 0);
    assert_eq!(tick_json["state"]["recent"].as_array().unwrap().len(), 1);
    let run_id = tick_json["state"]["recent"][0]["run_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 6. Inspect run detail and toggle `seen` state.
    let (detail_code, detail_body) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id),
        Some("test-secret-token"),
        None,
    );
    assert_eq!(detail_code, 200);
    let detail_json: Value = serde_json::from_str(&detail_body).unwrap();
    assert_eq!(detail_json["receipt"]["seen"], true);
    assert_eq!(
        detail_json["receipt"]["summary"],
        "Worker summary header:\n- Added README update\n- Committed on branch"
    );
    assert_eq!(detail_json["cep_held"], false);
    assert_eq!(detail_json["branch_exists"], true);
    assert!(detail_json["branch_checked_out_in"].is_null());
    assert_eq!(
        detail_json["resume_cli_command"],
        "saisonnier resume feat/ui-edited"
    );
    assert_eq!(detail_json["commits"].as_array().unwrap().len(), 1);
    assert!(detail_json["diff"]
        .as_str()
        .unwrap()
        .contains("ran Edited prompt from UI"));
    assert!(detail_json["pending_task"].is_null());
    let detail_turns = detail_json["turns"].as_array().unwrap();
    assert_eq!(detail_turns.len(), 1);
    assert_eq!(detail_turns[0]["index"], 1);
    assert_eq!(detail_turns[0]["prompt"], "Edited prompt from UI");
    assert!(detail_turns[0]["turn"].get("parcelle").is_none());
    assert_eq!(detail_turns[0]["turn"]["host_key"], "local");
    assert_eq!(detail_turns[0]["turn"]["repo_key"], "my-repo");
    assert_eq!(detail_turns[0]["commits"].as_array().unwrap().len(), 1);
    assert!(detail_turns[0]["diff"]
        .as_str()
        .unwrap()
        .contains("ran Edited prompt from UI"));

    let (seen_code, seen_body) = http_call(
        port,
        "POST",
        &format!("/api/runs/{}/seen?seen=0", run_id),
        Some("test-secret-token"),
        None,
    );
    assert_eq!(seen_code, 200);
    let seen_json: Value = serde_json::from_str(&seen_body).unwrap();
    assert_eq!(seen_json["receipt"]["seen"], false);

    // Lock syrah under this run to verify `resume_cli_command` uses `<cep>` while held.
    let git = GitRunner::new(&repo_dir, false);
    let syrah_wt = list_worktrees(&git)
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    git_core::worktree::lock_worktree(
        &git,
        &syrah_wt.path,
        Some(&format!("saisonnier:{} (feat/ui-edited)", run_id)),
    )
    .unwrap();
    let (held_detail_code, held_detail_body) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id),
        Some("test-secret-token"),
        None,
    );
    assert_eq!(held_detail_code, 200);
    let held_detail_json: Value = serde_json::from_str(&held_detail_body).unwrap();
    assert_eq!(held_detail_json["cep_held"], true);
    assert_eq!(
        held_detail_json["resume_cli_command"],
        "saisonnier resume syrah"
    );
    git_core::worktree::unlock_worktree(&git, &syrah_wt.path).unwrap();

    // 7. Trigger resume on the finished run (inline mode).
    let expected_session_path = detail_json["receipt"]["session_path"]
        .as_str()
        .unwrap()
        .to_string();
    let expected_session_id = detail_json["receipt"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!expected_session_path.is_empty());
    assert!(!expected_session_id.is_empty());

    let (res_code, res_body) = http_call(
        port,
        "POST",
        &format!("/api/runs/{}/resume", run_id),
        Some("test-secret-token"),
        Some(&json!({ "mode": "inline", "model": "sonnet:high" })),
    );
    assert_eq!(res_code, 200, "resume failed: {}", res_body);
    assert_eq!(
        fs::read_to_string(&resume_marker).unwrap().trim(),
        format!(
            "syrah|feat/ui-edited|{}|{}|sonnet:high",
            expected_session_path, expected_session_id
        )
    );

    // 7b. Verify branch recovery in UI: deleted branch (`branch_exists: false`, `branch_action: "recreate"`)
    //     and branch checked out in main worktree (`branch_checked_out_in: "my-repo"`, `branch_action: "detach_holder"`).
    run_git(&repo_dir, &["branch", "-D", "feat/ui-edited"]);
    let (_, deleted_detail_body) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id),
        Some("test-secret-token"),
        None,
    );
    let deleted_detail_json: Value = serde_json::from_str(&deleted_detail_body).unwrap();
    assert_eq!(deleted_detail_json["branch_exists"], false);

    let (default_recreate_code, default_recreate_body) = http_call(
        port,
        "POST",
        &format!("/api/runs/{}/resume", run_id),
        Some("test-secret-token"),
        Some(&json!({ "mode": "inline" })),
    );
    assert_eq!(
        default_recreate_code, 200,
        "default recreate resume failed: {}",
        default_recreate_body
    );
    assert!(git.branch_exists("feat/ui-edited", None));

    run_git(&repo_dir, &["branch", "-D", "feat/ui-edited"]);
    let (recreate_code, recreate_body) = http_call(
        port,
        "POST",
        &format!("/api/runs/{}/resume", run_id),
        Some("test-secret-token"),
        Some(&json!({ "mode": "inline", "branch_action": "recreate" })),
    );
    assert_eq!(
        recreate_code, 200,
        "recreate resume failed: {}",
        recreate_body
    );
    assert!(git.branch_exists("feat/ui-edited", None));

    run_git(&repo_dir, &["checkout", "feat/ui-edited"]);
    let (_, holder_detail_body) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id),
        Some("test-secret-token"),
        None,
    );
    let holder_detail_json: Value = serde_json::from_str(&holder_detail_body).unwrap();
    assert_eq!(holder_detail_json["branch_exists"], true);
    assert_eq!(holder_detail_json["branch_checked_out_in"], "my-repo");
    // Because `.vignoble.toml` is untracked in `my-repo`, `branch_holder_can_detach` is false until excluded/cleaned.
    assert_eq!(holder_detail_json["branch_holder_can_detach"], false);

    let (detach_code, detach_body) = http_call(
        port,
        "POST",
        &format!("/api/runs/{}/resume", run_id),
        Some("test-secret-token"),
        Some(&json!({ "mode": "inline", "branch_action": "detach" })),
    );
    assert_eq!(detach_code, 200, "detach resume failed: {}", detach_body);

    fs::write(repo_dir.join(".git/info/exclude"), ".vignoble.toml\n").unwrap();
    let (_, clean_holder_body) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id),
        Some("test-secret-token"),
        None,
    );
    let clean_holder_json: Value = serde_json::from_str(&clean_holder_body).unwrap();
    assert_eq!(clean_holder_json["branch_holder_can_detach"], true);

    let (detach_holder_code, detach_holder_body) = http_call(
        port,
        "POST",
        &format!("/api/runs/{}/resume", run_id),
        Some("test-secret-token"),
        Some(&json!({ "mode": "inline", "branch_action": "detach_holder" })),
    );
    assert_eq!(
        detach_holder_code, 200,
        "detach_holder resume failed: {}",
        detach_holder_body
    );
    run_git(&repo_dir, &["checkout", "main"]);

    // 7c. Trigger resume in tmux mode using the server's configured fake tmux binary.
    #[cfg(unix)]
    {
        fs::write(&resume_marker, "").unwrap();
        let (tmux_res_code, tmux_res_body) = http_call(
            port,
            "POST",
            &format!("/api/runs/{}/resume", run_id),
            Some("test-secret-token"),
            Some(&json!({ "mode": "tmux", "model": "opus:high" })),
        );

        assert_eq!(tmux_res_code, 200, "tmux resume failed: {}", tmux_res_body);
        let tmux_res_json: Value = serde_json::from_str(&tmux_res_body).unwrap();
        assert_eq!(tmux_res_json["mode"], "tmux");
        assert_eq!(tmux_res_json["attach_command"], "saisonnier resume syrah");
        assert_eq!(
            tmux_res_json["tmux_session"],
            format!("saisonnier-{}", run_id)
        );
        assert_eq!(
            fs::read_to_string(&resume_marker).unwrap().trim(),
            format!(
                "syrah|feat/ui-edited|{}|{}|opus:high",
                expected_session_path, expected_session_id
            )
        );
        let logged_tmux_args: Vec<String> = fs::read_to_string(&tmux_args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            &logged_tmux_args[..4],
            &[
                "new-session".to_string(),
                "-d".to_string(),
                "-s".to_string(),
                format!("saisonnier-{}", run_id),
            ]
        );
    }

    // 7c. Enqueue a follow-up task while syrah is claimed, verify run-now ordering, then release syrah.
    let (fu_code, fu_body) = http_call(
        port,
        "POST",
        &format!("/api/runs/{}/resume", run_id),
        Some("test-secret-token"),
        Some(&json!({
            "mode": "followup",
            "follow_up_prompt": "Follow up on branch",
            "no_tick": true
        })),
    );
    assert_eq!(fu_code, 200, "followup resume failed: {}", fu_body);
    let fu_json: Value = serde_json::from_str(&fu_body).unwrap();
    assert!(fu_json["state"]["queued"].as_array().unwrap().is_empty());
    assert_eq!(
        fu_json["state"]["recent"][0]["pending_task"]["prompt"],
        "Follow up on branch"
    );

    // Because syrah is claimed by the earlier resume, enqueueing while busy keeps the follow-up in queue
    // if no free cep exists, or starts it if syrah was released. Ensure queue is drained cleanly.
    let (rel_code, rel_body) = http_call(
        port,
        "POST",
        "/api/worktrees/syrah/release",
        Some("test-secret-token"),
        Some(&json!({ "no_tick": true })),
    );
    assert_eq!(rel_code, 200, "release failed: {}", rel_body);

    let (drain_code, _) = http_call(
        port,
        "POST",
        "/api/tick",
        Some("test-secret-token"),
        Some(&json!({ "inline": true })),
    );
    assert_eq!(drain_code, 200);

    let (multi_detail_code, multi_detail_body) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id),
        Some("test-secret-token"),
        None,
    );
    assert_eq!(multi_detail_code, 200);
    let multi_detail_json: Value = serde_json::from_str(&multi_detail_body).unwrap();
    assert!(multi_detail_json["pending_task"].is_null());
    let multi_turns = multi_detail_json["turns"].as_array().unwrap();
    assert!(multi_turns.len() >= 2);
    let last_turn = multi_turns.last().unwrap();
    assert_eq!(last_turn["prompt"], "Follow up on branch");
    assert_eq!(last_turn["commits"].as_array().unwrap().len(), 1);
    assert!(last_turn["diff"]
        .as_str()
        .unwrap()
        .contains("ran Follow up on branch"));

    // 8. Clean finished runs.
    let (clean_code, clean_body) = http_call(
        port,
        "POST",
        "/api/clean",
        Some("test-secret-token"),
        Some(&json!({ "all": true })),
    );
    assert_eq!(clean_code, 200);
    let clean_json: Value = serde_json::from_str(&clean_body).unwrap();
    assert_eq!(clean_json["state"]["recent"].as_array().unwrap().len(), 0);
}

#[test]
fn test_ui_server_labels_lifecycle() {
    let tmp = tempdir().unwrap();
    let repo_dir = tmp.path().join("labeled-repo");
    init_repo(&repo_dir);

    let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = '''
if [ ! -f "$SAISONNIER_SESSION_PATH" ]; then
  printf '{"type":"session","id":"00000000-0000-4000-8000-000000000555"}\n' > "$SAISONNIER_SESSION_PATH"
fi
printf '{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Handled: %s"}]}}\n' "$SAISONNIER_PROMPT" >> "$SAISONNIER_SESSION_PATH"
echo "labels=$SAISONNIER_LABELS" >> README.md
git add README.md
git commit -m "Labeled worker commit"
'''
"#;
    fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_state = Arc::new(ServerState::new(
        repo_dir.clone(),
        false,
        "label-test-token".to_string(),
        port,
    ));

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = handle_connection(stream, &server_state);
        }
    });

    let (wt_code, _) = http_call(
        port,
        "POST",
        "/api/worktrees",
        Some("label-test-token"),
        Some(&json!({ "name": "merlot" })),
    );
    assert_eq!(wt_code, 200);

    // 1. Enqueue a task with initial title, labels map (including multi-value), and spec list.
    let (enq_code, enq_body) = http_call(
        port,
        "POST",
        "/api/tasks",
        Some("label-test-token"),
        Some(&json!({
            "title": "  Auth Feature v1  ",
            "prompt": "Build auth feature",
            "branch": "feat/auth",
            "labels": {
                "feature": ["auth"],
                "env": "staging",
                "depends-on": ["3", "5"]
            },
            "label": ["+priority=high"],
            "no_tick": true
        })),
    );
    assert_eq!(enq_code, 200, "enqueue failed: {}", enq_body);
    let enq_json: Value = serde_json::from_str(&enq_body).unwrap();
    let queued = &enq_json["state"]["queued"][0];
    let task_id = queued["task_id"].as_str().unwrap().to_string();
    assert_eq!(queued["title"], "Auth Feature v1");
    assert_eq!(
        queued["labels"],
        json!({
            "depends-on": ["3", "5"],
            "env": ["staging"],
            "feature": ["auth"],
            "priority": ["high"]
        })
    );

    // Reject invalid label keys when enqueuing.
    let (bad_enq_code, _) = http_call(
        port,
        "POST",
        "/api/tasks",
        Some("label-test-token"),
        Some(&json!({
            "prompt": "Bad label",
            "labels": { "bad key": "val" },
            "no_tick": true
        })),
    );
    assert_eq!(bad_enq_code, 400);

    // 2. Edit queued task title and labels via PATCH /api/tasks/:id (without prompt).
    let (patch_code, patch_body) = http_call(
        port,
        "PATCH",
        &format!("/api/tasks/{}", task_id),
        Some("label-test-token"),
        Some(&json!({
            "title": "Auth Feature v2",
            "labels": {
                "feature": ["auth"],
                "team": ["identity"],
                "depends-on": ["3", "5"]
            }
        })),
    );
    assert_eq!(patch_code, 200, "patch task failed: {}", patch_body);
    let patch_json: Value = serde_json::from_str(&patch_body).unwrap();
    assert_eq!(patch_json["state"]["queued"][0]["title"], "Auth Feature v2");
    assert_eq!(
        patch_json["state"]["queued"][0]["labels"],
        json!({
            "depends-on": ["3", "5"],
            "feature": ["auth"],
            "team": ["identity"]
        })
    );

    // 3. Execute tick inline so the task becomes a finished run with inherited title and labels.
    let (tick_code, tick_body) = http_call(
        port,
        "POST",
        "/api/tick",
        Some("label-test-token"),
        Some(&json!({ "inline": true })),
    );
    assert_eq!(tick_code, 200, "tick failed: {}", tick_body);
    let tick_json: Value = serde_json::from_str(&tick_body).unwrap();
    let run_summary = &tick_json["state"]["recent"][0];
    let run_id = run_summary["run_id"].as_str().unwrap().to_string();
    assert_eq!(run_summary["title"], "Auth Feature v2");
    assert_eq!(
        run_summary["labels"],
        json!({
            "depends-on": ["3", "5"],
            "feature": ["auth"],
            "team": ["identity"]
        })
    );

    // 4. Update RunReceipt title via PATCH /api/runs/:id (and verify clearing with "" then setting again)
    //    and update RunReceipt labels via PATCH /api/runs/:id/labels using specs (+key:val, -key).
    let (clear_title_code, clear_title_body) = http_call(
        port,
        "PATCH",
        &format!("/api/runs/{}", run_id),
        Some("label-test-token"),
        Some(&json!({ "title": "   " })),
    );
    assert_eq!(
        clear_title_code, 200,
        "clear title failed: {}",
        clear_title_body
    );
    let clear_title_json: Value = serde_json::from_str(&clear_title_body).unwrap();
    assert!(clear_title_json["receipt"]["title"].is_null());

    let (set_title_code, set_title_body) = http_call(
        port,
        "POST",
        &format!("/api/runs/{}/title", run_id),
        Some("label-test-token"),
        Some(&json!({ "title": "OAuth PKCE Flow" })),
    );
    assert_eq!(set_title_code, 200, "set title failed: {}", set_title_body);
    let set_title_json: Value = serde_json::from_str(&set_title_body).unwrap();
    assert_eq!(set_title_json["receipt"]["title"], "OAuth PKCE Flow");
    assert_eq!(
        set_title_json["state"]["recent"][0]["title"],
        "OAuth PKCE Flow"
    );
    let (run_lbl_code, run_lbl_body) = http_call(
        port,
        "PATCH",
        &format!("/api/runs/{}/labels", run_id),
        Some("label-test-token"),
        Some(&json!({
            "specs": ["+stage:review", "-team:identity", "-feature:auth", "feature=oauth,pkce"]
        })),
    );
    assert_eq!(
        run_lbl_code, 200,
        "run label update failed: {}",
        run_lbl_body
    );
    let run_lbl_json: Value = serde_json::from_str(&run_lbl_body).unwrap();
    assert_eq!(
        run_lbl_json["receipt"]["labels"],
        json!({
            "depends-on": ["3", "5"],
            "feature": ["oauth", "pkce"],
            "stage": ["review"]
        })
    );
    assert_eq!(
        run_lbl_json["state"]["recent"][0]["labels"],
        json!({
            "depends-on": ["3", "5"],
            "feature": ["oauth", "pkce"],
            "stage": ["review"]
        })
    );

    // 5. Enqueue follow-up run with no_tick=true and verify it inherits the receipt's updated multi-value labels.
    let (fu_code, fu_body) = http_call(
        port,
        "POST",
        &format!("/api/runs/{}/resume", run_id),
        Some("label-test-token"),
        Some(&json!({
            "mode": "followup",
            "follow_up_prompt": "Add OAuth PKCE test coverage",
            "no_tick": true
        })),
    );
    assert_eq!(fu_code, 200, "followup failed: {}", fu_body);
    let fu_json: Value = serde_json::from_str(&fu_body).unwrap();
    assert!(fu_json["state"]["queued"].as_array().unwrap().is_empty());
    assert_eq!(fu_json["state"]["recent"][0]["turn_count"], 1);
    let followup_task = &fu_json["state"]["recent"][0]["pending_task"];
    assert_eq!(followup_task["branch"], "feat/auth");
    assert_eq!(followup_task["title"], "OAuth PKCE Flow");
    assert_eq!(followup_task["continue_from"], json!(run_id));
    assert_eq!(
        followup_task["labels"],
        json!({
            "depends-on": ["3", "5"],
            "feature": ["oauth", "pkce"],
            "stage": ["review"]
        })
    );

    let (pending_detail_code, pending_detail_body) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id),
        Some("label-test-token"),
        None,
    );
    assert_eq!(pending_detail_code, 200);
    let pending_detail_json: Value = serde_json::from_str(&pending_detail_body).unwrap();
    assert_eq!(
        pending_detail_json["pending_task"]["task_id"],
        followup_task["task_id"]
    );
    assert_eq!(
        pending_detail_json["pending_task"]["prompt"],
        "Add OAuth PKCE test coverage"
    );
    assert_eq!(pending_detail_json["turns"].as_array().unwrap().len(), 1);

    // 6. Execute tick inline for the same-branch follow-up task and verify it reopens the parent run in place.
    let (fu_tick_code, fu_tick_body) = http_call(
        port,
        "POST",
        "/api/tick",
        Some("label-test-token"),
        Some(&json!({ "inline": true })),
    );
    assert_eq!(fu_tick_code, 200, "followup tick failed: {}", fu_tick_body);
    let fu_tick_json: Value = serde_json::from_str(&fu_tick_body).unwrap();
    let recent_runs = fu_tick_json["state"]["recent"].as_array().unwrap();
    assert_eq!(recent_runs.len(), 1);
    let parent_run = &recent_runs[0];
    assert_eq!(parent_run["run_id"], json!(run_id));
    assert_eq!(parent_run["turn_count"], 2);
    assert!(parent_run["pending_task"].is_null());
    assert_eq!(parent_run["turns"].as_array().unwrap().len(), 2);

    let (turn2_detail_code, turn2_detail_body) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id),
        Some("label-test-token"),
        None,
    );
    assert_eq!(turn2_detail_code, 200);
    let turn2_detail_json: Value = serde_json::from_str(&turn2_detail_body).unwrap();
    assert!(turn2_detail_json["pending_task"].is_null());
    assert_eq!(turn2_detail_json["commits"].as_array().unwrap().len(), 2);
    let turns_detail = turn2_detail_json["turns"].as_array().unwrap();
    assert_eq!(turns_detail.len(), 2);
    assert_eq!(turns_detail[0]["index"], 1);
    assert_eq!(turns_detail[0]["prompt"], "Build auth feature");
    assert_eq!(turns_detail[0]["commits"].as_array().unwrap().len(), 1);
    assert!(turns_detail[0]["diff"]
        .as_str()
        .unwrap()
        .contains("feature:auth"));
    assert_eq!(turns_detail[1]["index"], 2);
    assert_eq!(turns_detail[1]["prompt"], "Add OAuth PKCE test coverage");
    assert_eq!(turns_detail[1]["commits"].as_array().unwrap().len(), 1);
    assert!(turns_detail[1]["diff"]
        .as_str()
        .unwrap()
        .contains("stage:review"));

    let parent_session_path = PathBuf::from(parent_run["session_path"].as_str().unwrap());
    let parent_session = fs::read_to_string(&parent_session_path).unwrap();
    assert_eq!(parent_session.lines().count(), 3);
    assert!(parent_session.contains("Handled: Build auth feature"));
    assert!(parent_session.contains("Handled: Add OAuth PKCE test coverage"));

    // Cross-branch continuation forks a new run ID seeded from the parent session.
    let (fork_enq_code, fork_enq_body) = http_call(
        port,
        "POST",
        &format!("/api/runs/{}/resume", run_id),
        Some("label-test-token"),
        Some(&json!({
            "mode": "followup",
            "follow_up_prompt": "Fork OAuth onto mobile branch",
            "no_tick": true
        })),
    );
    assert_eq!(
        fork_enq_code, 200,
        "cross-branch followup enqueue failed: {}",
        fork_enq_body
    );
    let fork_enq_json: Value = serde_json::from_str(&fork_enq_body).unwrap();
    assert!(fork_enq_json["state"]["queued"]
        .as_array()
        .unwrap()
        .is_empty());
    let fork_task_id = fork_enq_json["state"]["recent"][0]["pending_task"]["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (fork_patch_code, fork_patch_body) = http_call(
        port,
        "PATCH",
        &format!("/api/tasks/{}", fork_task_id),
        Some("label-test-token"),
        Some(&json!({ "branch": "feat/auth-mobile" })),
    );
    assert_eq!(
        fork_patch_code, 200,
        "cross-branch task patch failed: {}",
        fork_patch_body
    );
    let fork_patch_json: Value = serde_json::from_str(&fork_patch_body).unwrap();
    assert!(fork_patch_json["state"]["recent"][0]["pending_task"].is_null());
    assert_eq!(
        fork_patch_json["state"]["queued"][0]["task_id"],
        json!(fork_task_id)
    );
    assert_eq!(
        fork_patch_json["state"]["queued"][0]["branch"],
        "feat/auth-mobile"
    );
    let (fork_code, fork_body) = http_call(
        port,
        "POST",
        "/api/tick",
        Some("label-test-token"),
        Some(&json!({ "inline": true })),
    );
    assert_eq!(fork_code, 200, "cross-branch fork failed: {}", fork_body);
    let fork_json: Value = serde_json::from_str(&fork_body).unwrap();
    let fork_recent = fork_json["state"]["recent"].as_array().unwrap();
    assert_eq!(fork_recent.len(), 2);
    let child_run = fork_recent
        .iter()
        .find(|r| r["run_id"].as_str() != Some(run_id.as_str()))
        .unwrap();
    assert_eq!(child_run["continue_from"], json!(run_id));
    assert_eq!(child_run["session_id"], parent_run["session_id"]);
    assert_eq!(child_run["turns"].as_array().unwrap().len(), 1);
    let child_session_path = PathBuf::from(child_run["session_path"].as_str().unwrap());
    let child_session = fs::read_to_string(&child_session_path).unwrap();
    assert_eq!(child_session.lines().count(), 4);
    assert!(child_session.starts_with(&parent_session));
    assert!(child_session.contains("Handled: Fork OAuth onto mobile branch"));
    let child_run_id = child_run["run_id"].as_str().unwrap().to_string();

    // 7. Clean finished runs by label filter and run ID.
    let (enq_auth_code, enq_auth_body) = http_call(
        port,
        "POST",
        "/api/tasks",
        Some("label-test-token"),
        Some(&json!({
            "title": "Auth Session Cleanup",
            "prompt": "Clean expired auth sessions",
            "branch": "feat/auth-cleanup",
            "labels": { "feature": ["auth"] },
            "inline": true
        })),
    );
    assert_eq!(
        enq_auth_code, 200,
        "auth run enqueue failed: {}",
        enq_auth_body
    );
    let enq_auth_json: Value = serde_json::from_str(&enq_auth_body).unwrap();
    let auth_run_id = enq_auth_json["state"]["recent"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["branch"] == "feat/auth-cleanup")
        .unwrap()["run_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (enq_unlabeled_code, enq_unlabeled_body) = http_call(
        port,
        "POST",
        "/api/tasks",
        Some("label-test-token"),
        Some(&json!({
            "title": "Unlabeled Chore",
            "prompt": "Update docs chore",
            "branch": "chore/unlabeled-docs",
            "labels": { "stage": ["qa"] },
            "inline": true
        })),
    );
    assert_eq!(
        enq_unlabeled_code, 200,
        "unlabeled run enqueue failed: {}",
        enq_unlabeled_body
    );
    let enq_unlabeled_json: Value = serde_json::from_str(&enq_unlabeled_body).unwrap();
    let unlabeled_run_id = enq_unlabeled_json["state"]["recent"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["branch"] == "chore/unlabeled-docs")
        .unwrap()["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        enq_unlabeled_json["state"]["recent"]
            .as_array()
            .unwrap()
            .len(),
        4
    );

    let (bad_clean_code, _) = http_call(
        port,
        "POST",
        "/api/clean",
        Some("label-test-token"),
        Some(&json!({ "filter": "feature:auth" })),
    );
    assert_eq!(bad_clean_code, 400);

    let (clean_auth_code, clean_auth_body) = http_call(
        port,
        "POST",
        "/api/clean",
        Some("label-test-token"),
        Some(&json!({ "filter": ["feature:auth"] })),
    );
    assert_eq!(
        clean_auth_code, 200,
        "clean feature:auth failed: {}",
        clean_auth_body
    );
    let clean_auth_json: Value = serde_json::from_str(&clean_auth_body).unwrap();
    let remaining_after_auth: Vec<&str> = clean_auth_json["state"]["recent"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["run_id"].as_str().unwrap())
        .collect();
    assert_eq!(remaining_after_auth.len(), 3);
    assert!(!remaining_after_auth.contains(&auth_run_id.as_str()));
    assert!(remaining_after_auth.contains(&run_id.as_str()));
    assert!(remaining_after_auth.contains(&child_run_id.as_str()));
    assert!(remaining_after_auth.contains(&unlabeled_run_id.as_str()));

    let (clean_oauth_one_code, clean_oauth_one_body) = http_call(
        port,
        "POST",
        "/api/clean",
        Some("label-test-token"),
        Some(&json!({
            "filter": ["feature:oauth"],
            "ids": [run_id]
        })),
    );
    assert_eq!(
        clean_oauth_one_code, 200,
        "clean single oauth run failed: {}",
        clean_oauth_one_body
    );
    let clean_oauth_one_json: Value = serde_json::from_str(&clean_oauth_one_body).unwrap();
    let remaining_after_oauth_one: Vec<&str> = clean_oauth_one_json["state"]["recent"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["run_id"].as_str().unwrap())
        .collect();
    assert_eq!(remaining_after_oauth_one.len(), 2);
    assert!(!remaining_after_oauth_one.contains(&run_id.as_str()));
    assert!(remaining_after_oauth_one.contains(&child_run_id.as_str()));
    assert!(remaining_after_oauth_one.contains(&unlabeled_run_id.as_str()));

    let (clean_oauth_rest_code, clean_oauth_rest_body) = http_call(
        port,
        "POST",
        "/api/clean",
        Some("label-test-token"),
        Some(&json!({ "filter": ["feature:oauth"] })),
    );
    assert_eq!(
        clean_oauth_rest_code, 200,
        "clean remaining feature:oauth failed: {}",
        clean_oauth_rest_body
    );
    let clean_oauth_rest_json: Value = serde_json::from_str(&clean_oauth_rest_body).unwrap();
    let remaining_after_oauth_rest: Vec<&str> = clean_oauth_rest_json["state"]["recent"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["run_id"].as_str().unwrap())
        .collect();
    assert_eq!(remaining_after_oauth_rest, vec![unlabeled_run_id.as_str()]);

    let (clean_unlabeled_code, clean_unlabeled_body) = http_call(
        port,
        "POST",
        "/api/clean",
        Some("label-test-token"),
        Some(&json!({ "filter": ["-feature"] })),
    );
    assert_eq!(
        clean_unlabeled_code, 200,
        "clean -feature failed: {}",
        clean_unlabeled_body
    );
    let clean_unlabeled_json: Value = serde_json::from_str(&clean_unlabeled_body).unwrap();
    assert_eq!(
        clean_unlabeled_json["state"]["recent"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn test_ui_server_hold_creation_toggling_and_run_task_now() {
    let tmp = tempdir().unwrap();
    let repo_dir = tmp.path().join("hold-repo");
    init_repo(&repo_dir);

    let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = '''
echo "ran $SAISONNIER_PROMPT" >> README.md
git add README.md
git commit -m "Held worker commit"
'''
"#;
    fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut state = ServerState::new(repo_dir.clone(), false, "hold-test-token".to_string(), port);
    state.tmux_program = PathBuf::from("/nonexistent/tmux");
    let server_state = Arc::new(state);

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = handle_connection(stream, &server_state);
        }
    });

    let (wt_code, _) = http_call(
        port,
        "POST",
        "/api/worktrees",
        Some("hold-test-token"),
        Some(&json!({ "name": "pinot" })),
    );
    assert_eq!(wt_code, 200);

    // 1. Enqueue a task with `hold: true` while a free cep (`pinot`) is available.
    let (enq_code, enq_body) = http_call(
        port,
        "POST",
        "/api/tasks",
        Some("hold-test-token"),
        Some(&json!({
            "prompt": "Held UI task",
            "branch": "feat/ui-held",
            "hold": true
        })),
    );
    assert_eq!(enq_code, 200, "enqueue failed: {}", enq_body);
    let enq_json: Value = serde_json::from_str(&enq_body).unwrap();
    assert_eq!(enq_json["state"]["queued"].as_array().unwrap().len(), 1);
    assert_eq!(enq_json["state"]["recent"].as_array().unwrap().len(), 0);
    assert_eq!(enq_json["state"]["queued"][0]["hold"], true);
    let task_id = enq_json["state"]["queued"][0]["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. Toggle `hold` off with `no_tick: true` and back on via PATCH /api/tasks/:id and POST /api/tasks/:id/{hold,unhold}.
    let (unhold_code, unhold_body) = http_call(
        port,
        "PATCH",
        &format!("/api/tasks/{}", task_id),
        Some("hold-test-token"),
        Some(&json!({ "hold": false, "no_tick": true })),
    );
    assert_eq!(unhold_code, 200);
    let unhold_json: Value = serde_json::from_str(&unhold_body).unwrap();
    assert_eq!(unhold_json["state"]["queued"][0]["hold"], false);
    assert_eq!(unhold_json["state"]["recent"].as_array().unwrap().len(), 0);

    let (rehold_code, rehold_body) = http_call(
        port,
        "POST",
        &format!("/api/tasks/{}/hold", task_id),
        Some("hold-test-token"),
        None,
    );
    assert_eq!(rehold_code, 200);
    let rehold_json: Value = serde_json::from_str(&rehold_body).unwrap();
    assert_eq!(rehold_json["state"]["queued"][0]["hold"], true);

    let (unhold_ep_code, unhold_ep_body) = http_call(
        port,
        "POST",
        &format!("/api/tasks/{}/unhold", task_id),
        Some("hold-test-token"),
        Some(&json!({ "no_tick": true })),
    );
    assert_eq!(unhold_ep_code, 200);
    let unhold_ep_json: Value = serde_json::from_str(&unhold_ep_body).unwrap();
    assert_eq!(unhold_ep_json["state"]["queued"][0]["hold"], false);
    assert_eq!(
        unhold_ep_json["state"]["recent"].as_array().unwrap().len(),
        0
    );

    let (patch_rehold_code, patch_rehold_body) = http_call(
        port,
        "PATCH",
        &format!("/api/tasks/{}", task_id),
        Some("hold-test-token"),
        Some(&json!({ "hold": true })),
    );
    assert_eq!(patch_rehold_code, 200);
    let patch_rehold_json: Value = serde_json::from_str(&patch_rehold_body).unwrap();
    assert_eq!(patch_rehold_json["state"]["queued"][0]["hold"], true);

    // 3. Enqueue a second held task, then unhold the first task without `no_tick`:
    //    since `pinot` is free, unholding automatically runs tick and completes the first task.
    let (enq2_code, enq2_body) = http_call(
        port,
        "POST",
        "/api/tasks",
        Some("hold-test-token"),
        Some(&json!({
            "prompt": "Second held UI task",
            "branch": "feat/ui-held-2",
            "hold": true
        })),
    );
    assert_eq!(enq2_code, 200);
    let enq2_json: Value = serde_json::from_str(&enq2_body).unwrap();
    let task2_id = enq2_json["state"]["queued"][1]["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (auto_unhold_code, auto_unhold_body) = http_call(
        port,
        "POST",
        &format!("/api/tasks/{}/unhold", task_id),
        Some("hold-test-token"),
        None,
    );
    assert_eq!(
        auto_unhold_code, 200,
        "unhold auto-tick failed: {}",
        auto_unhold_body
    );
    let auto_unhold_json: Value = serde_json::from_str(&auto_unhold_body).unwrap();
    assert_eq!(
        auto_unhold_json["state"]["queued"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        auto_unhold_json["state"]["queued"][0]["task_id"],
        json!(task2_id)
    );
    assert_eq!(
        auto_unhold_json["state"]["recent"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        auto_unhold_json["state"]["recent"][0]["branch"],
        "feat/ui-held"
    );
    assert_eq!(
        auto_unhold_json["state"]["recent"][0]["status"],
        "completed"
    );

    // 4. Call `POST /api/tasks/:id/run` on the remaining held task: it clears `hold` and runs immediately on `pinot`.
    let (run_code, run_body) = http_call(
        port,
        "POST",
        &format!("/api/tasks/{}/run", task2_id),
        Some("hold-test-token"),
        None,
    );
    assert_eq!(run_code, 200, "run_task_now failed: {}", run_body);
    let run_json: Value = serde_json::from_str(&run_body).unwrap();
    assert_eq!(run_json["state"]["queued"].as_array().unwrap().len(), 0);
    assert_eq!(run_json["state"]["recent"].as_array().unwrap().len(), 2);
    let branches: Vec<&str> = run_json["state"]["recent"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["branch"].as_str().unwrap())
        .collect();
    assert!(branches.contains(&"feat/ui-held"));
    assert!(branches.contains(&"feat/ui-held-2"));
}

#[test]
fn test_dispatch_api_oneshot_state_and_enqueue_with_version_envelope() {
    let tmp = tempdir().unwrap();
    let repo_dir = tmp.path().join("oneshot-repo");
    init_repo(&repo_dir);

    let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = "true"
"#;
    fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();

    let state_payload = dispatch_api_oneshot(&repo_dir, false, "GET", "/api/state", &[]).unwrap();
    assert_eq!(state_payload["version"], json!(crate::VERSION));
    assert_eq!(state_payload["api_version"], json!(API_VERSION));
    assert_eq!(state_payload["repo_name"], json!("oneshot-repo"));
    assert!(state_payload["worktrees"].is_array());
    assert_eq!(state_payload["queued"], json!([]));
    assert_eq!(state_payload["active"], json!([]));
    assert_eq!(state_payload["recent"], json!([]));

    let stripped_state = dispatch_api_oneshot(&repo_dir, false, "get", "state", &[]).unwrap();
    assert_eq!(stripped_state["version"], json!(crate::VERSION));
    assert_eq!(stripped_state["api_version"], json!(API_VERSION));
    assert_eq!(stripped_state["repo_name"], json!("oneshot-repo"));

    let body = serde_json::to_vec(&json!({
        "title": "Oneshot Task",
        "prompt": "Implement oneshot test",
        "branch": "feat/oneshot",
        "no_tick": true
    }))
    .unwrap();
    let enq_payload = dispatch_api_oneshot(&repo_dir, false, "POST", "/api/tasks", &body).unwrap();
    assert_eq!(enq_payload["ok"], json!(true));
    assert_eq!(enq_payload["version"], json!(crate::VERSION));
    assert_eq!(enq_payload["api_version"], json!(API_VERSION));
    assert_eq!(enq_payload["state"]["version"], json!(crate::VERSION));
    assert_eq!(enq_payload["state"]["api_version"], json!(API_VERSION));
    assert_eq!(enq_payload["state"]["queued"].as_array().unwrap().len(), 1);
    assert_eq!(
        enq_payload["state"]["queued"][0]["title"],
        json!("Oneshot Task")
    );
    assert_eq!(
        enq_payload["state"]["queued"][0]["branch"],
        json!("feat/oneshot")
    );
}

#[test]
fn test_dispatch_parcelle_api_local_executes_in_process() {
    let tmp = tempdir().unwrap();
    let repo_dir = tmp.path().join("local-parcelle-repo");
    init_repo(&repo_dir);

    let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = "true"
"#;
    fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();

    let parcelle = ParcelleConfig::local(repo_dir.display().to_string());
    let state = dispatch_parcelle_api(
        &parcelle,
        "local-parcelle-repo",
        "GET",
        "/api/state",
        &[],
        false,
    )
    .unwrap();
    assert_eq!(state["version"], json!(crate::VERSION));
    assert_eq!(state["api_version"], json!(API_VERSION));
    assert_eq!(state["repo_name"], json!("local-parcelle-repo"));

    let body = serde_json::to_vec(&json!({
        "title": "Local Parcelle Task",
        "prompt": "Enqueue in-process",
        "branch": "feat/local-parcelle",
        "no_tick": true
    }))
    .unwrap();
    let enq = dispatch_parcelle_api(
        &parcelle,
        "local-parcelle-repo",
        "POST",
        "/api/tasks",
        &body,
        false,
    )
    .unwrap();
    assert_eq!(enq["ok"], json!(true));
    assert_eq!(
        enq["state"]["queued"][0]["branch"],
        json!("feat/local-parcelle")
    );
}

#[cfg(unix)]
#[test]
fn test_dispatch_parcelle_api_remote_healthy_drift_legacy_and_incompatible_api() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let control_dir = tmp.path().join("ssh-ctrl");
    fs::create_dir_all(&control_dir).unwrap();
    fs::set_permissions(&control_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let ssh_log = tmp.path().join("ssh-calls.txt");
    let write_fake_ssh = |name: &str, body: &str| -> PathBuf {
        let path = tmp.path().join(name);
        fs::write(&path, body).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    };

    // (a) Healthy remote `vignoble api` (plus compatible RemoteBehind version drift badge and stdin forwarding).
    let healthy_ssh = write_fake_ssh(
        "fake-ssh-healthy",
        &format!(
            "#!/bin/sh\nbody=\"$(cat)\"\nprintf 'ARGS=%s|STDIN=%s\\n' \"$*\" \"$body\" >> '{}'\nprintf '{{\"ok\":true,\"version\":\"0.0.1\",\"api_version\":{},\"repo_name\":\"remote-web-ui\",\"state\":{{\"version\":\"0.0.1\",\"api_version\":{},\"repo_name\":\"remote-web-ui\",\"worktrees\":[],\"queued\":[],\"active\":[],\"recent\":[]}}}}\\n'\n",
            ssh_log.display(),
            API_VERSION,
            API_VERSION
        ),
    );

    let parcelle = ParcelleConfig::remote("devbox", "/work/web-ui");
    let payload = dispatch_parcelle_api_with_ssh(
        &parcelle,
        "devbox/web-ui",
        "POST",
        "/api/tasks",
        b"{\"prompt\":\"Remote task\"}",
        false,
        Some(&healthy_ssh),
        Some(&control_dir),
    )
    .unwrap();

    let expected_badge = format!(
        "v0.0.1 → v{} available",
        crate::VERSION.trim_start_matches('v')
    );
    assert_eq!(payload["version"], json!("0.0.1"));
    assert_eq!(payload["api_version"], json!(API_VERSION));
    assert_eq!(payload["repo_name"], json!("remote-web-ui"));
    assert_eq!(payload["version_drift"], json!(expected_badge));
    assert_eq!(payload["state"]["version_drift"], json!(expected_badge));

    let logged = fs::read_to_string(&ssh_log).unwrap();
    assert!(logged.contains("-o ControlMaster=auto"));
    assert!(logged.contains("-o BatchMode=yes"));
    assert!(logged.contains("devbox /bin/sh -c "));
    assert!(logged.contains(
        "VIGNOBLE_PARCELLE='\\''devbox/web-ui'\\'' VIGNOBLE_HOST_KEY='\\''devbox'\\'' vignoble api --cwd"
    ));
    assert!(logged.contains("/work/web-ui"));
    assert!(logged.contains(" -- "));
    assert!(logged.contains("POST"));
    assert!(logged.contains("/api/tasks"));
    assert!(logged.contains("|STDIN={\"prompt\":\"Remote task\"}"));

    // (b) Legacy remote binary without `api` subcommand.
    let legacy_ssh = write_fake_ssh(
        "fake-ssh-legacy",
        "#!/bin/sh\necho \"Error: Unknown command 'api'. Available suite tools: sarment, cep, saisonnier\" >&2\nexit 1\n",
    );
    let legacy_err = dispatch_parcelle_api_with_ssh(
        &parcelle,
        "devbox/web-ui",
        "GET",
        "/api/state",
        &[],
        false,
        Some(&legacy_ssh),
        Some(&control_dir),
    )
    .unwrap_err();
    assert_eq!(
        legacy_err.to_string(),
        "Remote vignoble is outdated — run 'vignoble update --parcelle devbox/web-ui'"
    );

    // (c1) Incompatible older remote `api_version`.
    let older_api_ssh = write_fake_ssh(
        "fake-ssh-older-api",
        "#!/bin/sh\nprintf '{\"version\":\"0.1.0\",\"api_version\":0,\"repo_name\":\"remote-web-ui\"}\\n'\n",
    );
    let older_api_err = dispatch_parcelle_api_with_ssh(
        &parcelle,
        "devbox/web-ui",
        "GET",
        "/api/state",
        &[],
        false,
        Some(&older_api_ssh),
        Some(&control_dir),
    )
    .unwrap_err();
    assert_eq!(
        older_api_err.to_string(),
        format!(
            "Incompatible remote vignoble api_version 0 (local: {}) — run 'vignoble update --parcelle devbox/web-ui'",
            API_VERSION
        )
    );

    // (c2) Incompatible newer remote `api_version`.
    let newer_api_ssh = write_fake_ssh(
        "fake-ssh-newer-api",
        &format!(
            "#!/bin/sh\nprintf '{{\"version\":\"99.0.0\",\"api_version\":{},\"repo_name\":\"remote-web-ui\"}}\\n'\n",
            API_VERSION + 1
        ),
    );
    let newer_api_err = dispatch_parcelle_api_with_ssh(
        &parcelle,
        "devbox/web-ui",
        "GET",
        "/api/state",
        &[],
        false,
        Some(&newer_api_ssh),
        Some(&control_dir),
    )
    .unwrap_err();
    assert_eq!(
        newer_api_err.to_string(),
        format!(
            "Remote vignoble api_version {} is newer than local ({}) — run 'vignoble update'",
            API_VERSION + 1,
            API_VERSION
        )
    );

    // (d) SSH BatchMode authentication failure.
    let auth_fail_ssh = write_fake_ssh(
        "fake-ssh-auth-fail",
        "#!/bin/sh\necho 'user@devbox: Permission denied (publickey).' >&2\nexit 255\n",
    );
    let auth_err = dispatch_parcelle_api_with_ssh(
        &parcelle,
        "devbox/web-ui",
        "GET",
        "/api/state",
        &[],
        false,
        Some(&auth_fail_ssh),
        Some(&control_dir),
    )
    .unwrap_err();
    assert_eq!(
        auth_err.to_string(),
        "🔒 SSH auth required — run 'vignoble visit devbox/web-ui'"
    );

    assert!(APP_JS.contains("vignoble visit "));
    assert!(APP_JS.contains("vignoble plant ~/path/to/repo"));
    assert!(!APP_JS.contains("parcelle visit "));
    assert!(!APP_JS.contains("parcelle plant "));

    // (e) Remote JSON error envelope on non-zero exit (matching `execute_api` stdout output).
    let json_err_ssh = write_fake_ssh(
        "fake-ssh-json-err",
        r#"#!/bin/sh
cat <<'EOF'
{"error":"No run receipt found matching 'run-999'","version":"0.4.0","api_version":1}
EOF
echo "Error: No run receipt found matching 'run-999'" >&2
exit 1
"#,
    );
    let json_err = dispatch_parcelle_api_with_ssh(
        &parcelle,
        "devbox/web-ui",
        "GET",
        "/api/runs/run-999",
        &[],
        false,
        Some(&json_err_ssh),
        Some(&control_dir),
    )
    .unwrap_err();
    assert_eq!(
        json_err.to_string(),
        "No run receipt found matching 'run-999'"
    );
}

#[test]
fn test_ui_server_zero_repo_startup_and_get_parcelles() {
    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let non_git_cwd = tmp.path().join("not-a-git-repo");
    let planted_repo = home_dir.join("planted-local");
    fs::create_dir_all(&home_dir).unwrap();
    fs::create_dir_all(&non_git_cwd).unwrap();
    init_repo(&planted_repo);
    let add_origin = std::process::Command::new("git")
        .args([
            "remote",
            "add",
            "origin",
            "https://github.com/ignored/by-static-config.git",
        ])
        .current_dir(&planted_repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(add_origin.status.success());
    let canonical_planted_repo = planted_repo.canonicalize().unwrap();

    let expand_ctx = PathExpandContext::for_home(&home_dir);
    let parcelles_path = default_parcelles_toml_path(&expand_ctx);
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "planted-local",
        &ParcelleConfig::local("~/planted-local"),
    )
    .unwrap();
    let mut remote_cfg = ParcelleConfig::remote("user@devbox", "/srv/remote-ui");
    remote_cfg.repo = Some("github.com/acme/remote-ui".to_string());
    upsert_parcelle_in_toml_file(&parcelles_path, "devbox/remote-ui", &remote_cfg).unwrap();

    let ssh_log = tmp.path().join("unexpected-ssh.log");
    let fake_ssh = tmp.path().join("fake-ssh-must-not-run");
    fs::write(
        &fake_ssh,
        format!(
            "#!/bin/sh\necho \"SSH called: $*\" >> '{}'\nexit 1\n",
            ssh_log.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake_ssh).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_ssh, perms).unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut state = ServerState::new(
        non_git_cwd.clone(),
        false,
        "zero-repo-token".to_string(),
        port,
    );
    state.expand_ctx = Some(expand_ctx);
    state.ssh_program = Some(fake_ssh);
    let server_state = Arc::new(state);

    assert!(server_state.build_saisonnier_context().is_err());

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = handle_connection(stream, &server_state);
        }
    });

    let (code, body) = http_call(port, "GET", "/api/parcelles", Some("zero-repo-token"), None);
    assert_eq!(code, 200, "GET /api/parcelles failed: {}", body);
    assert!(
        !ssh_log.exists(),
        "GET /api/parcelles must not invoke ssh, but logged: {:?}",
        fs::read_to_string(&ssh_log).ok()
    );
    let json_resp: Value = serde_json::from_str(&body).unwrap();
    let parcelles = json_resp["parcelles"].as_array().unwrap();
    assert_eq!(parcelles.len(), 2);
    assert_eq!(parcelles[0]["id"], json!("devbox/remote-ui"));
    assert_eq!(parcelles[0]["is_current"], json!(false));
    assert_eq!(parcelles[0]["planted"], json!(true));
    assert_eq!(parcelles[0]["is_remote"], json!(true));
    assert_eq!(parcelles[0]["host"], json!("user@devbox"));
    assert_eq!(parcelles[0]["host_key"], json!("devbox"));
    assert_eq!(parcelles[0]["repo_key"], json!("github.com/acme/remote-ui"));
    assert_eq!(parcelles[0]["repo_key_is_dirname_fallback"], json!(false));
    assert!(parcelles[0].get("version_drift").is_some());
    assert!(parcelles[0]["version_drift"].is_null());

    assert_eq!(parcelles[1]["id"], json!("planted-local"));
    assert_eq!(
        parcelles[1]["path"],
        json!(canonical_planted_repo.display().to_string())
    );
    assert_eq!(parcelles[1]["is_current"], json!(false));
    assert_eq!(parcelles[1]["planted"], json!(true));
    assert_eq!(parcelles[1]["is_remote"], json!(false));
    assert!(parcelles[1]["host"].is_null());
    assert_eq!(parcelles[1]["host_key"], json!("local"));
    assert_eq!(parcelles[1]["repo_key"], json!("planted-local"));
    assert_eq!(parcelles[1]["repo_key_is_dirname_fallback"], json!(true));
    assert!(parcelles[1].get("version_drift").is_some());
    assert!(parcelles[1]["version_drift"].is_null());

    let (current_code, current_body) = http_call(
        port,
        "GET",
        "/api/state?parcelle=current",
        Some("zero-repo-token"),
        None,
    );
    assert_eq!(
        current_code, 400,
        "expected 400 for parcelle=current outside git repo, got: {}",
        current_body
    );

    let (state_code, state_body) = http_call(
        port,
        "GET",
        "/api/state?parcelle=planted-local",
        Some("zero-repo-token"),
        None,
    );
    assert_eq!(state_code, 200, "GET /api/state failed: {}", state_body);
    let state_json: Value = serde_json::from_str(&state_body).unwrap();
    assert_eq!(state_json["repo_name"], json!("planted-local"));
}

#[test]
fn test_ui_server_unplanted_current_repo_and_plant_endpoint() {
    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let current_repo = tmp.path().join("unplanted-repo");
    let other_repo = tmp.path().join("other-repo");
    fs::create_dir_all(&home_dir).unwrap();
    for repo in [&current_repo, &other_repo] {
        init_repo(repo);
    }
    let add_origin = std::process::Command::new("git")
        .args([
            "remote",
            "add",
            "origin",
            "https://github.com/owner/unplanted-repo.git",
        ])
        .current_dir(&current_repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(add_origin.status.success());

    let expand_ctx = PathExpandContext::for_home(&home_dir);
    let parcelles_path = default_parcelles_toml_path(&expand_ctx);
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "other-repo",
        &ParcelleConfig::local(other_repo.display().to_string()),
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut state = ServerState::new(
        current_repo.clone(),
        false,
        "plant-test-token".to_string(),
        port,
    );
    state.expand_ctx = Some(expand_ctx.clone());
    let server_state = Arc::new(state);

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = handle_connection(stream, &server_state);
        }
    });

    let (code, body) = http_call(
        port,
        "GET",
        "/api/parcelles",
        Some("plant-test-token"),
        None,
    );
    assert_eq!(code, 200);
    let before_json: Value = serde_json::from_str(&body).unwrap();
    let before_list = before_json["parcelles"].as_array().unwrap();
    assert_eq!(before_list.len(), 2);
    assert_eq!(before_list[0]["id"], json!("current"));
    assert_eq!(before_list[0]["name"], json!("unplanted-repo"));
    assert_eq!(before_list[0]["is_current"], json!(true));
    assert_eq!(before_list[0]["planted"], json!(false));
    assert_eq!(before_list[0]["host_key"], json!("local"));
    assert_eq!(
        before_list[0]["repo_key"],
        json!("github.com/owner/unplanted-repo")
    );
    assert_eq!(before_list[0]["repo_key_is_dirname_fallback"], json!(false));
    assert_eq!(before_list[1]["id"], json!("other-repo"));
    assert_eq!(before_list[1]["is_current"], json!(false));
    assert_eq!(before_list[1]["planted"], json!(true));
    assert_eq!(before_list[1]["host_key"], json!("local"));
    assert_eq!(before_list[1]["repo_key"], json!("other-repo"));
    assert_eq!(before_list[1]["repo_key_is_dirname_fallback"], json!(true));

    let (plant_code, plant_body) = http_call(
        port,
        "POST",
        "/api/parcelles/plant",
        Some("plant-test-token"),
        None,
    );
    assert_eq!(plant_code, 200, "plant failed: {}", plant_body);
    let plant_json: Value = serde_json::from_str(&plant_body).unwrap();
    assert_eq!(plant_json["ok"], json!(true));
    assert_eq!(plant_json["name"], json!("unplanted-repo"));
    assert_eq!(plant_json["parcelle"]["id"], json!("unplanted-repo"));
    assert_eq!(plant_json["parcelle"]["is_current"], json!(true));
    assert_eq!(plant_json["parcelle"]["planted"], json!(true));
    assert_eq!(plant_json["parcelle"]["host_key"], json!("local"));
    assert_eq!(
        plant_json["parcelle"]["repo_key"],
        json!("github.com/owner/unplanted-repo")
    );
    assert_eq!(
        plant_json["parcelle"]["repo_key_is_dirname_fallback"],
        json!(false)
    );

    let registered = load_registered_parcelles(&expand_ctx).unwrap();
    assert_eq!(
        registered
            .get("unplanted-repo")
            .and_then(|c| c.repo.as_deref()),
        Some("github.com/owner/unplanted-repo")
    );

    let (after_code, after_body) = http_call(
        port,
        "GET",
        "/api/parcelles",
        Some("plant-test-token"),
        None,
    );
    assert_eq!(after_code, 200);
    let after_json: Value = serde_json::from_str(&after_body).unwrap();
    let after_list = after_json["parcelles"].as_array().unwrap();
    assert_eq!(after_list.len(), 2);
    assert_eq!(after_list[0]["id"], json!("unplanted-repo"));
    assert_eq!(after_list[0]["is_current"], json!(true));
    assert_eq!(after_list[0]["planted"], json!(true));
    assert_eq!(after_list[0]["host_key"], json!("local"));
    assert_eq!(
        after_list[0]["repo_key"],
        json!("github.com/owner/unplanted-repo")
    );
    assert_eq!(after_list[0]["repo_key_is_dirname_fallback"], json!(false));
}

#[cfg(unix)]
#[test]
fn test_ui_server_parcelle_routing_local_remote_and_security_boundary() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let primary_repo = tmp.path().join("primary-repo");
    let second_local = tmp.path().join("second-local");
    let control_dir = tmp.path().join("ssh-ctrl");
    fs::create_dir_all(&home_dir).unwrap();
    fs::create_dir_all(&control_dir).unwrap();
    fs::set_permissions(&control_dir, fs::Permissions::from_mode(0o700)).unwrap();

    for repo in [&primary_repo, &second_local] {
        init_repo(repo);
    }

    let expand_ctx = PathExpandContext::for_home(&home_dir);
    let parcelles_path = default_parcelles_toml_path(&expand_ctx);
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "second-local",
        &ParcelleConfig::local(second_local.display().to_string()),
    )
    .unwrap();
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "devbox/remote-app",
        &ParcelleConfig::remote("devbox", "/srv/remote-app"),
    )
    .unwrap();
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "devbox/remote-api",
        &ParcelleConfig::remote("user@devbox.corp", "/srv/remote-api"),
    )
    .unwrap();

    let ssh_log = tmp.path().join("ssh-route.log");
    let ssh_fail_marker = tmp.path().join("ssh-fail-marker");
    let fake_ssh = tmp.path().join("fake-ssh-route");
    let fake_ssh_body = format!(
        "#!/bin/sh\n\
         printf 'SSH=%s\\n' \"$*\" >> '{}'\n\
         if [ -f '{}' ]; then\n\
           echo 'remote update failed on host' >&2\n\
           exit 1\n\
         fi\n\
         case \"$*\" in\n\
           *\"vignoble update --yes\"*)\n\
             echo 'vignoble updated to v{}'\n\
             exit 0\n\
             ;;\n\
         esac\n\
         printf '{{\"version\":\"0.0.1\",\"api_version\":{},\"repo_name\":\"remote-app\",\"main_repo_root\":\"/srv/remote-app\",\"config\":{{\"default_profile\":\"pi\",\"default_model\":null,\"branch_template\":\"saisonnier/{{run_id}}\",\"base\":\"main\",\"profiles\":[],\"tmux_available\":true}},\"worktrees\":[],\"queued\":[],\"active\":[],\"recent\":[]}}\\n'\n",
        ssh_log.display(),
        ssh_fail_marker.display(),
        crate::VERSION,
        API_VERSION
    );
    fs::write(&fake_ssh, fake_ssh_body).unwrap();
    let mut perms = fs::metadata(&fake_ssh).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_ssh, perms).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut state = ServerState::new(
        primary_repo.clone(),
        false,
        "route-test-token".to_string(),
        port,
    );
    state.expand_ctx = Some(expand_ctx);
    state.ssh_program = Some(fake_ssh);
    state.ssh_control_dir = Some(control_dir);
    let server_state = Arc::new(state);
    let server_state_for_thread = Arc::clone(&server_state);

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = handle_connection(stream, &server_state_for_thread);
        }
    });

    // 1. Default and `parcelle=current` route to primary-repo.
    let (c_code, c_body) = http_call(
        port,
        "GET",
        "/api/state?parcelle=current",
        Some("route-test-token"),
        None,
    );
    assert_eq!(c_code, 200);
    let c_json: Value = serde_json::from_str(&c_body).unwrap();
    assert_eq!(c_json["repo_name"], json!("primary-repo"));

    // 2. `parcelle=second-local` routes in-process to second-local.
    let (l_code, l_body) = http_call(
        port,
        "GET",
        "/api/state?parcelle=second-local",
        Some("route-test-token"),
        None,
    );
    assert_eq!(l_code, 200, "second-local failed: {}", l_body);
    let l_json: Value = serde_json::from_str(&l_body).unwrap();
    assert_eq!(l_json["repo_name"], json!("second-local"));

    // 2b. `X-Vignoble-Parcelle: second-local` header routes in-process to second-local.
    let mut hdr_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    hdr_stream
        .write_all(
            format!(
                "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Vignoble-Token: route-test-token\r\nX-Vignoble-Parcelle: second-local\r\nConnection: close\r\n\r\n",
                port
            )
            .as_bytes(),
        )
        .unwrap();
    let mut hdr_resp = String::new();
    hdr_stream.read_to_string(&mut hdr_resp).unwrap();
    assert!(hdr_resp.starts_with("HTTP/1.1 200"));
    let hdr_body = hdr_resp.split_once("\r\n\r\n").unwrap().1;
    let hdr_json: Value = serde_json::from_str(hdr_body).unwrap();
    assert_eq!(hdr_json["repo_name"], json!("second-local"));

    // 3. `parcelle=devbox/remote-app` routes via SSH `vignoble api --cwd /srv/remote-app`.
    let (r_code, r_body) = http_call(
        port,
        "GET",
        "/api/state?parcelle=devbox%2Fremote-app",
        Some("route-test-token"),
        None,
    );
    assert_eq!(r_code, 200, "remote-app failed: {}", r_body);
    let r_json: Value = serde_json::from_str(&r_body).unwrap();
    assert_eq!(r_json["repo_name"], json!("remote-app"));
    assert!(r_json["version_drift"]
        .as_str()
        .unwrap()
        .contains("v0.0.1 → v"));

    let ssh_logged = fs::read_to_string(&ssh_log).unwrap();
    assert!(ssh_logged.contains(
        "VIGNOBLE_PARCELLE='\\''devbox/remote-app'\\'' VIGNOBLE_HOST_KEY='\\''devbox'\\'' vignoble api --cwd"
    ));
    assert!(ssh_logged.contains("/srv/remote-app"));
    assert!(ssh_logged.contains("/api/state"));

    // 4. Unknown parcelle IDs, raw filesystem paths, and SSH host specs are rejected with HTTP 400.
    for bad_parcelle in [
        "unknown-parcelle",
        "/tmp/second-local",
        "../second-local",
        "~/second-local",
        "user@devbox:/srv/remote-app",
        "-oProxyCommand=evil",
    ] {
        let encoded = percent_encode_query_component(bad_parcelle);
        let (bad_code, bad_body) = http_call(
            port,
            "GET",
            &format!("/api/state?parcelle={}", encoded),
            Some("route-test-token"),
            None,
        );
        assert_eq!(
            bad_code, 400,
            "expected 400 for parcelle '{}', got {}: {}",
            bad_parcelle, bad_code, bad_body
        );
    }

    // 5. `inline: true` on a remote parcelle is rejected with HTTP 400.
    let (inline_code, inline_body) = http_call(
        port,
        "POST",
        "/api/tasks/task-123/unhold?parcelle=devbox%2Fremote-app",
        Some("route-test-token"),
        Some(&json!({ "inline": true })),
    );
    assert_eq!(inline_code, 400, "expected 400, got: {}", inline_body);
    assert!(inline_body.contains("inline: true"));

    // 6. POST /api/hosts/<host_key>/update enforces auth, validates host keys, and updates each host once.
    fs::write(&ssh_log, "").unwrap();

    let (unauth_host_code, _) = http_call(port, "POST", "/api/hosts/devbox/update", None, None);
    assert_eq!(unauth_host_code, 403);

    let mut bad_origin_host_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    bad_origin_host_stream
        .write_all(
            format!(
                "POST /api/hosts/devbox/update HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example.com\r\nX-Vignoble-Token: route-test-token\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
                port
            )
            .as_bytes(),
        )
        .unwrap();
    let mut bad_origin_host_resp = String::new();
    bad_origin_host_stream
        .read_to_string(&mut bad_origin_host_resp)
        .unwrap();
    assert!(bad_origin_host_resp.starts_with("HTTP/1.1 403"));
    assert_eq!(fs::read_to_string(&ssh_log).unwrap(), "");

    for bad_host_key in ["nope", "local", "%20%20"] {
        let (unknown_code, unknown_body) = http_call(
            port,
            "POST",
            &format!("/api/hosts/{}/update", bad_host_key),
            Some("route-test-token"),
            None,
        );
        assert_eq!(
            unknown_code, 400,
            "expected 400 for host key '{}', got {}: {}",
            bad_host_key, unknown_code, unknown_body
        );
        assert!(!unknown_body.contains(&home_dir.display().to_string()));
        assert!(!unknown_body.contains("/srv/remote-app"));
        assert!(!unknown_body.contains("parcelles.toml"));
    }
    assert_eq!(fs::read_to_string(&ssh_log).unwrap(), "");

    let (upd_code, upd_body) = http_call(
        port,
        "POST",
        "/api/hosts/devbox/update?parcelle=devbox%2Fremote-app",
        Some("route-test-token"),
        Some(&json!({ "version": "--injected-flag" })),
    );
    assert_eq!(upd_code, 200, "host update failed: {}", upd_body);
    let upd_json: Value = serde_json::from_str(&upd_body).unwrap();
    assert_eq!(upd_json["ok"], json!(true));
    assert_eq!(upd_json["host_key"], json!("devbox"));
    assert_eq!(upd_json["host"], json!("user@devbox.corp"));
    assert_eq!(
        upd_json["parcelles"],
        json!(["devbox/remote-api", "devbox/remote-app"])
    );
    assert_eq!(upd_json["version"], json!(crate::VERSION));
    assert!(upd_json["message"]
        .as_str()
        .unwrap()
        .contains("Updated host 'devbox'"));

    let update_ssh_logged = fs::read_to_string(&ssh_log).unwrap();
    let update_lines: Vec<&str> = update_ssh_logged.lines().collect();
    assert_eq!(
        update_lines.len(),
        1,
        "expected exactly one SSH invocation for host 'devbox', got: {:?}",
        update_lines
    );
    assert!(update_lines[0].contains("-o BatchMode=yes"));
    assert!(update_lines[0].contains("user@devbox.corp"));
    assert!(update_lines[0].contains("vignoble update --yes"));
    assert!(!update_lines[0].contains("--injected-flag"));
    assert!(!update_lines[0].contains("vignoble api"));

    // Reject concurrent updates for the same host key while an update is in progress.
    fs::write(&ssh_log, "").unwrap();
    server_state
        .updating_hosts
        .lock()
        .unwrap()
        .insert("devbox".to_string());
    let (busy_code, busy_body) = http_call(
        port,
        "POST",
        "/api/hosts/devbox/update",
        Some("route-test-token"),
        None,
    );
    assert_eq!(
        busy_code, 400,
        "expected 400 when host update is busy: {}",
        busy_body
    );
    assert!(busy_body.contains("already in progress"));
    assert_eq!(fs::read_to_string(&ssh_log).unwrap(), "");
    server_state.updating_hosts.lock().unwrap().remove("devbox");

    // Non-zero SSH exit status returns HTTP 400 and releases the host update lock.
    fs::write(&ssh_fail_marker, "1").unwrap();
    let (fail_code, fail_body) = http_call(
        port,
        "POST",
        "/api/hosts/devbox/update",
        Some("route-test-token"),
        None,
    );
    assert_eq!(fail_code, 400, "expected 400 on SSH failure: {}", fail_body);
    assert!(fail_body.contains("remote update failed on host"));
    assert!(!server_state
        .updating_hosts
        .lock()
        .unwrap()
        .contains("devbox"));
    fs::remove_file(&ssh_fail_marker).unwrap();
}

#[test]
fn test_ui_server_main_worktree_pool_toggle() {
    let tmp = tempdir().unwrap();
    let repo_dir = tmp.path().join("my-repo");
    init_repo(&repo_dir);
    let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = "true"
"#;
    fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();
    run_git(&repo_dir, &["add", ".vignoble.toml"]);
    run_git(&repo_dir, &["commit", "--amend", "-m", "Initial commit"]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_state = Arc::new(ServerState::new(
        repo_dir.clone(),
        false,
        "main-pool-token".to_string(),
        port,
    ));

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = handle_connection(stream, &server_state);
        }
    });

    let (init_code, init_body) =
        http_call(port, "GET", "/api/state", Some("main-pool-token"), None);
    assert_eq!(init_code, 200);
    let init_json: Value = serde_json::from_str(&init_body).unwrap();
    assert_eq!(init_json["config"]["use_main_worktree"], json!(false));

    let (enq_code, enq_body) = http_call(
        port,
        "POST",
        "/api/tasks",
        Some("main-pool-token"),
        Some(&json!({
            "prompt": "Run on main once pool fallback is enabled",
            "no_tick": true
        })),
    );
    assert_eq!(enq_code, 200, "enqueue failed: {}", enq_body);
    let enq_json: Value = serde_json::from_str(&enq_body).unwrap();
    assert_eq!(enq_json["state"]["queued"].as_array().unwrap().len(), 1);

    let (en_code, en_body) = http_call(
        port,
        "POST",
        "/api/worktrees/main-pool",
        Some("main-pool-token"),
        Some(&json!({ "enabled": true, "inline": true })),
    );
    assert_eq!(en_code, 200, "enable failed: {}", en_body);
    let en_json: Value = serde_json::from_str(&en_body).unwrap();
    assert_eq!(en_json["ok"], json!(true));
    assert_eq!(en_json["state"]["config"]["use_main_worktree"], json!(true));
    assert_eq!(en_json["state"]["queued"].as_array().unwrap().len(), 0);
    assert_eq!(en_json["state"]["recent"].as_array().unwrap().len(), 1);
    let git = GitRunner::new(&repo_dir, false);
    assert_eq!(
        git_core::worktree::get_use_main_worktree_config(&git),
        Some(true)
    );

    let (dis_code, dis_body) = http_call(
        port,
        "POST",
        "/api/worktrees/main-pool",
        Some("main-pool-token"),
        Some(&json!({ "enabled": false, "inline": true })),
    );
    assert_eq!(dis_code, 200, "disable failed: {}", dis_body);
    let dis_json: Value = serde_json::from_str(&dis_body).unwrap();
    assert_eq!(dis_json["ok"], json!(true));
    assert_eq!(
        dis_json["state"]["config"]["use_main_worktree"],
        json!(false)
    );
    assert_eq!(
        git_core::worktree::get_use_main_worktree_config(&git),
        Some(false)
    );
}

#[test]
fn test_ui_server_run_detail_with_held_dirty_worktree_preserves_index_lock() {
    let tmp = tempdir().unwrap();
    let repo_dir = tmp.path().join("dirty-lock-repo");
    init_repo(&repo_dir);

    let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = '''
echo "uncommitted worker edit" >> README.md
'''
"#;
    fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();
    run_git(&repo_dir, &["add", ".vignoble.toml"]);
    run_git(&repo_dir, &["commit", "--amend", "-m", "Initial commit"]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_state = Arc::new(ServerState::new(
        repo_dir.clone(),
        false,
        "lock-test-token".to_string(),
        port,
    ));

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = handle_connection(stream, &server_state);
        }
    });

    let (wt_code, _) = http_call(
        port,
        "POST",
        "/api/worktrees",
        Some("lock-test-token"),
        Some(&json!({ "name": "syrah" })),
    );
    assert_eq!(wt_code, 200);

    let (enq_code, _) = http_call(
        port,
        "POST",
        "/api/tasks",
        Some("lock-test-token"),
        Some(&json!({
            "prompt": "Leave dirty edit in syrah",
            "branch": "feat/dirty-held",
            "no_tick": true
        })),
    );
    assert_eq!(enq_code, 200);

    let (tick_code, tick_body) = http_call(
        port,
        "POST",
        "/api/tick",
        Some("lock-test-token"),
        Some(&json!({ "inline": true })),
    );
    assert_eq!(tick_code, 200, "tick failed: {}", tick_body);
    let tick_json: Value = serde_json::from_str(&tick_body).unwrap();
    let run_id = tick_json["state"]["recent"][0]["run_id"]
        .as_str()
        .unwrap()
        .to_string();

    let git = GitRunner::new(&repo_dir, false);
    let syrah_wt = list_worktrees(&git)
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert!(syrah_wt.locked.is_none());

    let (stashed_code, stashed_body) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id),
        Some("lock-test-token"),
        None,
    );
    assert_eq!(stashed_code, 200, "stashed detail failed: {}", stashed_body);
    let stashed_json: Value = serde_json::from_str(&stashed_body).unwrap();
    assert_eq!(stashed_json["cep_held"], json!(false));
    assert!(stashed_json["receipt"]["paused_stash_sha"]
        .as_str()
        .is_some());
    assert!(stashed_json["worktree_status"]
        .as_str()
        .unwrap()
        .contains("README.md"));
    assert!(stashed_json["diff"]
        .as_str()
        .unwrap()
        .contains("uncommitted worker edit"));

    git_core::worktree::checkout_branch_in_worktree(
        &git,
        &syrah_wt.path,
        "feat/dirty-held",
        false,
        None,
    )
    .unwrap();
    git_core::worktree::lock_worktree(
        &git,
        &syrah_wt.path,
        Some(&format!("saisonnier:{} (feat/dirty-held)", run_id)),
    )
    .unwrap();
    fs::write(syrah_wt.path.join("README.md"), "uncommitted worker edit\n").unwrap();

    let wt_git_dir = PathBuf::from(
        git.git(&[
            "-C",
            syrah_wt.path.to_string_lossy().as_ref(),
            "rev-parse",
            "--git-dir",
        ])
        .unwrap(),
    );
    let index_lock = if wt_git_dir.is_absolute() {
        wt_git_dir.join("index.lock")
    } else {
        syrah_wt.path.join(wt_git_dir).join("index.lock")
    };
    fs::write(&index_lock, b"active-index-lock").unwrap();

    let (detail_code, detail_body) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id),
        Some("lock-test-token"),
        None,
    );
    assert_eq!(detail_code, 200, "detail failed: {}", detail_body);
    let detail_json: Value = serde_json::from_str(&detail_body).unwrap();
    assert_eq!(detail_json["cep_held"], json!(true));
    assert!(detail_json["worktree_status"]
        .as_str()
        .unwrap()
        .contains("README.md"));
    assert!(detail_json["diff_stat"]
        .as_str()
        .unwrap()
        .contains("README.md"));
    assert!(detail_json["diff"]
        .as_str()
        .unwrap()
        .contains("uncommitted worker edit"));
    assert!(detail_json["turns"][0]["diff"]
        .as_str()
        .unwrap()
        .contains("uncommitted worker edit"));
    assert_eq!(fs::read(&index_lock).unwrap(), b"active-index-lock");
}

fn make_test_receipt(
    ctx: &saisonnier::commands::ExecutionContext,
    run_id: &str,
    cep: &str,
    branch: &str,
    status: saisonnier::store::RunStatus,
    start_sha: &str,
    prompt_text: &str,
) -> saisonnier::store::RunReceipt {
    let prompt_file = ctx.store.write_prompt(run_id, prompt_text).unwrap();
    saisonnier::store::RunReceipt {
        schema_version: saisonnier::store::SCHEMA_VERSION,
        run_id: run_id.to_string(),
        task_id: format!("task-{}", run_id),
        title: None,
        cep: cep.to_string(),
        branch: branch.to_string(),
        base: Some("main".to_string()),
        start_sha: start_sha.to_string(),
        end_sha: if status == saisonnier::store::RunStatus::Running {
            None
        } else {
            Some(start_sha.to_string())
        },
        profile: "worker".to_string(),
        model: None,
        prompt_file,
        log_path: ctx.store.log_path(run_id),
        session_path: ctx.store.session_path(run_id),
        session_id: format!("session-{}", run_id),
        tmux_session: String::new(),
        pid: if status == saisonnier::store::RunStatus::Running {
            Some(std::process::id())
        } else {
            None
        },
        started_at: "2026-12-02T12:00:00Z".to_string(),
        finished_at: if status == saisonnier::store::RunStatus::Running {
            None
        } else {
            Some("2026-12-02T12:05:00Z".to_string())
        },
        exit_code: if status == saisonnier::store::RunStatus::Running {
            None
        } else {
            Some(0)
        },
        status,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    }
}

#[test]
fn test_ui_api_hold_running_worker_creates_paused_receipt_and_held_task() {
    std::env::remove_var("VIGNOBLE_SAISONNIER");
    let tmp = tempdir().unwrap();
    let repo_dir = tmp.path().join("hold-ui-repo");
    init_repo(&repo_dir);

    let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = '''
echo "completed $SAISONNIER_PROMPT" >> README.md
git add -A
git commit -q -m "Worker commit"
'''
"#;
    fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();
    run_git(&repo_dir, &["add", ".vignoble.toml"]);
    run_git(&repo_dir, &["commit", "--amend", "-m", "Initial commit"]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_state = Arc::new(ServerState::new(
        repo_dir.clone(),
        false,
        "hold-test-token".to_string(),
        port,
    ));

    let ctx = server_state.build_saisonnier_context().unwrap();

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = handle_connection(stream, &server_state);
        }
    });

    let (js_code, js_bundle) = http_call(port, "GET", "/app.js", None, None);
    assert_eq!(js_code, 200);
    assert!(js_bundle.contains("Hold & Release Cep"));
    assert!(js_bundle.contains("Retry failed turn"));

    let (wt_code, _) = http_call(
        port,
        "POST",
        "/api/worktrees",
        Some("hold-test-token"),
        Some(&json!({ "name": "syrah" })),
    );
    assert_eq!(wt_code, 200);

    let syrah_wt = list_worktrees(&ctx.git)
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    let start_sha = git_core::worktree::worktree_head_sha(&ctx.git, &syrah_wt.path).unwrap();

    let run_id = "20261202-120000000-hold01";
    git_core::worktree::lock_worktree(
        &ctx.git,
        &syrah_wt.path,
        Some(&format!("saisonnier:{} (feat/pause-ui)", run_id)),
    )
    .unwrap();
    git_core::worktree::checkout_branch_in_worktree(
        &ctx.git,
        &syrah_wt.path,
        "feat/pause-ui",
        true,
        Some("main"),
    )
    .unwrap();
    fs::write(syrah_wt.path.join("README.md"), "# Modified before hold\n").unwrap();
    fs::write(syrah_wt.path.join("untracked_note.txt"), "untracked wip\n").unwrap();
    git_core::worktree::set_agent_marker(&ctx.git, "syrah", "💬").unwrap();

    let receipt = make_test_receipt(
        &ctx,
        run_id,
        "syrah",
        "feat/pause-ui",
        saisonnier::store::RunStatus::Running,
        &start_sha,
        "Original worker prompt",
    );
    ctx.store.write_receipt(&receipt).unwrap();

    let (hold_code, hold_body) = http_call(
        port,
        "POST",
        &format!("/api/runs/{}/hold", run_id),
        Some("hold-test-token"),
        Some(&json!({ "now": true, "no_tick": true })),
    );
    assert_eq!(hold_code, 200, "hold failed: {}", hold_body);
    let hold_json: Value = serde_json::from_str(&hold_body).unwrap();
    assert_eq!(hold_json["ok"], json!(true));
    assert_eq!(hold_json["state"]["active"].as_array().unwrap().len(), 0);
    assert_eq!(hold_json["state"]["recent"][0]["run_id"], json!(run_id));
    assert_eq!(hold_json["state"]["recent"][0]["status"], json!("paused"));
    assert_eq!(hold_json["state"]["recent"][0]["cep_held"], json!(false));
    assert!(hold_json["state"]["recent"][0]["paused_stash_sha"]
        .as_str()
        .is_some());

    let queued = hold_json["state"]["queued"].as_array().unwrap();
    assert_eq!(queued.len(), 0);
    let held_pending = &hold_json["state"]["recent"][0]["pending_task"];
    assert_eq!(held_pending["hold"], json!(true));
    assert_eq!(held_pending["paused_from_run"], json!(run_id));
    assert_eq!(held_pending["continue_from"], json!(run_id));
    assert_eq!(held_pending["branch"], json!("feat/pause-ui"));

    let (fup_code, fup_body) = http_call(
        port,
        "POST",
        &format!("/api/runs/{}/resume", run_id),
        Some("hold-test-token"),
        Some(&json!({
            "mode": "followup",
            "follow_up_prompt": "Finish after pause",
            "no_tick": true
        })),
    );
    assert_eq!(fup_code, 200, "followup failed: {}", fup_body);
    let fup_json: Value = serde_json::from_str(&fup_body).unwrap();
    let fup_queued = fup_json["state"]["queued"].as_array().unwrap();
    assert_eq!(fup_queued.len(), 0);
    let fup_pending = &fup_json["state"]["recent"][0]["pending_task"];
    assert_eq!(fup_pending["hold"], json!(false));
    assert_eq!(fup_pending["continue_from"], json!(run_id));
    assert!(fup_pending["paused_from_run"].is_null());

    let run_id_2 = "20261202-120100000-hold02";
    git_core::worktree::lock_worktree(
        &ctx.git,
        &syrah_wt.path,
        Some(&format!("saisonnier:{} (feat/pause-alias)", run_id_2)),
    )
    .unwrap();
    git_core::worktree::checkout_branch_in_worktree(
        &ctx.git,
        &syrah_wt.path,
        "feat/pause-alias",
        true,
        Some("main"),
    )
    .unwrap();
    git_core::worktree::set_agent_marker(&ctx.git, "syrah", "❓").unwrap();
    let receipt_2 = make_test_receipt(
        &ctx,
        run_id_2,
        "syrah",
        "feat/pause-alias",
        saisonnier::store::RunStatus::Running,
        &start_sha,
        "Second worker",
    );
    ctx.store.write_receipt(&receipt_2).unwrap();

    let (pause_code, pause_body) = http_call(
        port,
        "POST",
        &format!("/api/runs/{}/pause", run_id_2),
        Some("hold-test-token"),
        Some(&json!({ "now": true, "timeout": 1, "inline": true })),
    );
    assert_eq!(pause_code, 200, "pause alias failed: {}", pause_body);
    let pause_json: Value = serde_json::from_str(&pause_body).unwrap();
    assert_eq!(pause_json["ok"], json!(true));
    let recent_runs = pause_json["state"]["recent"].as_array().unwrap();
    assert!(recent_runs
        .iter()
        .any(|r| r["run_id"] == json!(run_id_2) && r["status"] == json!("paused")));
    assert!(recent_runs
        .iter()
        .any(|r| r["branch"] == json!("feat/pause-ui") && r["status"] == json!("completed")));
}

#[test]
fn test_collect_git_review_info_renders_paused_stash_diff_when_cep_released() {
    let tmp = tempdir().unwrap();
    let repo_dir = tmp.path().join("stash-review-repo");
    init_repo(&repo_dir);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_state = Arc::new(ServerState::new(
        repo_dir.clone(),
        false,
        "stash-review-token".to_string(),
        port,
    ));
    let ctx = server_state.build_saisonnier_context().unwrap();

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = handle_connection(stream, &server_state);
        }
    });

    let (wt_code, _) = http_call(
        port,
        "POST",
        "/api/worktrees",
        Some("stash-review-token"),
        Some(&json!({ "name": "syrah" })),
    );
    assert_eq!(wt_code, 200);

    let syrah_wt = list_worktrees(&ctx.git)
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    let start_sha = git_core::worktree::worktree_head_sha(&ctx.git, &syrah_wt.path).unwrap();

    let run_id_1 = "20261202-130000000-stash1";
    git_core::worktree::checkout_branch_in_worktree(
        &ctx.git,
        &syrah_wt.path,
        "feat/stash-only",
        true,
        Some("main"),
    )
    .unwrap();
    fs::write(
        syrah_wt.path.join("README.md"),
        "# Stashed tracked change\n",
    )
    .unwrap();
    fs::write(
        syrah_wt.path.join("new_untracked.rs"),
        "pub fn stashed_helper() {}\n",
    )
    .unwrap();
    let stash_sha_1 =
        git_core::worktree::snapshot_and_clean_worktree(&ctx.git, &syrah_wt.path, run_id_1)
            .unwrap()
            .expect("expected stash sha");
    git_core::worktree::release_worktree_to_pool(&ctx.git, &syrah_wt.path, "syrah", false).unwrap();

    let mut receipt_1 = make_test_receipt(
        &ctx,
        run_id_1,
        "syrah",
        "feat/stash-only",
        saisonnier::store::RunStatus::Paused,
        &start_sha,
        "Stash only run",
    );
    receipt_1.paused_stash_sha = Some(stash_sha_1);
    ctx.store.write_receipt(&receipt_1).unwrap();

    let (code_1, body_1) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id_1),
        Some("stash-review-token"),
        None,
    );
    assert_eq!(code_1, 200, "detail 1 failed: {}", body_1);
    let json_1: Value = serde_json::from_str(&body_1).unwrap();
    assert_eq!(json_1["cep_held"], json!(false));
    assert!(json_1["worktree_status"]
        .as_str()
        .unwrap()
        .contains("README.md"));
    assert!(json_1["worktree_status"]
        .as_str()
        .unwrap()
        .contains("new_untracked.rs"));
    assert!(json_1["diff_stat"]
        .as_str()
        .unwrap()
        .contains("new_untracked.rs"));
    let diff_1 = json_1["diff"].as_str().unwrap();
    assert!(diff_1.contains("# Stashed tracked change"));
    assert!(diff_1.contains("pub fn stashed_helper() {}"));

    let run_id_2 = "20261202-130100000-stash2";
    git_core::worktree::checkout_branch_in_worktree(
        &ctx.git,
        &syrah_wt.path,
        "feat/commit-and-stash",
        true,
        Some("main"),
    )
    .unwrap();
    fs::write(syrah_wt.path.join("committed.txt"), "committed line\n").unwrap();
    run_git(&syrah_wt.path, &["add", "committed.txt"]);
    run_git(&syrah_wt.path, &["commit", "-m", "Add committed.txt"]);
    let end_sha_2 = git_core::worktree::worktree_head_sha(&ctx.git, &syrah_wt.path).unwrap();

    fs::write(syrah_wt.path.join("wip_after_commit.txt"), "stashed wip\n").unwrap();
    let stash_sha_2 =
        git_core::worktree::snapshot_and_clean_worktree(&ctx.git, &syrah_wt.path, run_id_2)
            .unwrap()
            .expect("expected stash sha 2");
    git_core::worktree::release_worktree_to_pool(&ctx.git, &syrah_wt.path, "syrah", false).unwrap();

    let mut receipt_2 = make_test_receipt(
        &ctx,
        run_id_2,
        "syrah",
        "feat/commit-and-stash",
        saisonnier::store::RunStatus::Paused,
        &start_sha,
        "Commit and stash run",
    );
    receipt_2.end_sha = Some(end_sha_2);
    receipt_2.paused_stash_sha = Some(stash_sha_2);
    ctx.store.write_receipt(&receipt_2).unwrap();

    let (code_2, body_2) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id_2),
        Some("stash-review-token"),
        None,
    );
    assert_eq!(code_2, 200, "detail 2 failed: {}", body_2);
    let json_2: Value = serde_json::from_str(&body_2).unwrap();
    assert_eq!(json_2["cep_held"], json!(false));
    assert_eq!(json_2["commits"].as_array().unwrap().len(), 1);
    assert!(json_2["diff_stat"]
        .as_str()
        .unwrap()
        .contains("committed.txt"));
    assert!(json_2["diff_stat"]
        .as_str()
        .unwrap()
        .contains("wip_after_commit.txt"));
    let diff_2 = json_2["diff"].as_str().unwrap();
    assert!(diff_2.contains("committed line"));
    assert!(diff_2.contains("stashed wip"));

    let run_id_3 = "20261202-130200000-stash3";
    let mut receipt_3 = make_test_receipt(
        &ctx,
        run_id_3,
        "syrah",
        "feat/stash-only",
        saisonnier::store::RunStatus::Paused,
        &start_sha,
        "Unsafe stash sha run",
    );
    receipt_3.paused_stash_sha = Some("--stat".to_string());
    ctx.store.write_receipt(&receipt_3).unwrap();

    let (code_3, body_3) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id_3),
        Some("stash-review-token"),
        None,
    );
    assert_eq!(code_3, 200, "detail 3 failed: {}", body_3);
    let json_3: Value = serde_json::from_str(&body_3).unwrap();
    assert_eq!(json_3["worktree_status"], json!(""));
    assert_eq!(json_3["diff"], json!(""));

    // Legacy multi-parent `git stash` commit on disk also renders tracked and untracked diffs.
    let run_id_4 = "20261202-130300000-legacy-stash";
    git_core::worktree::checkout_branch_in_worktree(
        &ctx.git,
        &syrah_wt.path,
        "feat/legacy-stash",
        true,
        Some("main"),
    )
    .unwrap();
    fs::write(syrah_wt.path.join("README.md"), "# Legacy stash tracked\n").unwrap();
    fs::write(
        syrah_wt.path.join("legacy_untracked.rs"),
        "pub fn legacy_stash_fn() {}\n",
    )
    .unwrap();
    run_git(
        &syrah_wt.path,
        &["stash", "push", "--include-untracked", "-m", "legacy-stash"],
    );
    let legacy_stash_sha = ctx
        .git
        .git(&["rev-parse", "--verify", "refs/stash@{0}"])
        .unwrap();
    ctx.git
        .git(&[
            "update-ref",
            &format!("refs/vignoble/paused/{}", run_id_4),
            &legacy_stash_sha,
        ])
        .unwrap();
    run_git(&syrah_wt.path, &["stash", "drop", "refs/stash@{0}"]);
    git_core::worktree::release_worktree_to_pool(&ctx.git, &syrah_wt.path, "syrah", false).unwrap();

    let mut receipt_4 = make_test_receipt(
        &ctx,
        run_id_4,
        "syrah",
        "feat/legacy-stash",
        saisonnier::store::RunStatus::Paused,
        &start_sha,
        "Legacy stash run",
    );
    receipt_4.paused_stash_sha = Some(legacy_stash_sha);
    ctx.store.write_receipt(&receipt_4).unwrap();

    let (code_4, body_4) = http_call(
        port,
        "GET",
        &format!("/api/runs/{}", run_id_4),
        Some("stash-review-token"),
        None,
    );
    assert_eq!(code_4, 200, "detail 4 failed: {}", body_4);
    let json_4: Value = serde_json::from_str(&body_4).unwrap();
    assert_eq!(json_4["cep_held"], json!(false));
    assert!(json_4["diff_stat"]
        .as_str()
        .unwrap()
        .contains("legacy_untracked.rs"));
    let diff_4 = json_4["diff"].as_str().unwrap();
    assert!(diff_4.contains("# Legacy stash tracked"));
    assert!(diff_4.contains("pub fn legacy_stash_fn() {}"));
}

#[test]
fn test_ui_server_enqueue_succeeds_when_auto_tick_fails() {
    let tmp = tempdir().unwrap();
    let repo_dir = tmp.path().join("my-repo");
    init_repo(&repo_dir);
    let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = "true"
"#;
    fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();
    run_git(&repo_dir, &["add", ".vignoble.toml"]);
    run_git(&repo_dir, &["commit", "-m", "Add config"]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut state = ServerState::new(repo_dir.clone(), false, "enq-tick-token".to_string(), port);
    state.tmux_program = PathBuf::from("/nonexistent-vignoble-tmux-binary");
    let server_state = Arc::new(state);

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = handle_connection(stream, &server_state);
        }
    });

    let (wt_code, _) = http_call(
        port,
        "POST",
        "/api/worktrees",
        Some("enq-tick-token"),
        Some(&json!({ "name": "syrah" })),
    );
    assert_eq!(wt_code, 200);

    // Enqueue a task whose `base` ref does not exist so `tick` fails during branch checkout
    // after the task is already written to the queue. The API still returns 200 OK with the
    // queued task in `state.queued` so the UI closes the enqueue modal instead of duplicating tasks.
    let (enq_code, enq_body) = http_call(
        port,
        "POST",
        "/api/tasks",
        Some("enq-tick-token"),
        Some(&json!({
            "title": "Task With Bad Base",
            "prompt": "Test enqueue when tick checkout fails",
            "branch": "feat/bad-base",
            "base": "nonexistent-base-ref"
        })),
    );
    assert_eq!(enq_code, 200, "enqueue failed: {}", enq_body);
    let enq_json: Value = serde_json::from_str(&enq_body).unwrap();
    assert_eq!(enq_json["ok"], json!(true));
    let queued = enq_json["state"]["queued"].as_array().unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0]["title"], json!("Task With Bad Base"));
    assert_eq!(queued[0]["branch"], json!("feat/bad-base"));
    assert_eq!(queued[0]["hold"], json!(true));
    assert!(queued[0]["last_error"]
        .as_str()
        .unwrap()
        .contains("nonexistent-base-ref"));
}

#[test]
fn test_ui_server_exposes_last_error_and_clears_on_edit_and_run_now() {
    let tmp = tempdir().unwrap();
    let repo_dir = tmp.path().join("my-repo");
    init_repo(&repo_dir);
    let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = '''
echo "ran $SAISONNIER_PROMPT" >> README.md
git add README.md
git commit -m "Worker commit"
'''
"#;
    fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();
    run_git(&repo_dir, &["add", ".vignoble.toml"]);
    run_git(&repo_dir, &["commit", "-m", "Add config"]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut state = ServerState::new(
        repo_dir.clone(),
        false,
        "last-error-token".to_string(),
        port,
    );
    state.tmux_program = PathBuf::from("/nonexistent-vignoble-tmux-binary");
    let server_state = Arc::new(state);
    let ctx = server_state.build_saisonnier_context().unwrap();

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = handle_connection(stream, &server_state);
        }
    });

    let (wt_code, _) = http_call(
        port,
        "POST",
        "/api/worktrees",
        Some("last-error-token"),
        Some(&json!({ "name": "syrah" })),
    );
    assert_eq!(wt_code, 200);

    // 1. Enqueue a task with a nonexistent base ref so auto-tick places it in Needs Fixing state.
    let (enq_code, enq_body) = http_call(
        port,
        "POST",
        "/api/tasks",
        Some("last-error-token"),
        Some(&json!({
            "title": "Needs Fix Task",
            "prompt": "Fix base ref and run",
            "branch": "feat/needs-fix",
            "base": "missing-base-ref"
        })),
    );
    assert_eq!(enq_code, 200, "enqueue failed: {}", enq_body);

    // Verify GET /api/state exposes `last_error` and `hold: true`.
    let (state_code, state_body) =
        http_call(port, "GET", "/api/state", Some("last-error-token"), None);
    assert_eq!(state_code, 200);
    let state_json: Value = serde_json::from_str(&state_body).unwrap();
    let queued = state_json["queued"].as_array().unwrap();
    assert_eq!(queued.len(), 1);
    let task_id = queued[0]["task_id"].as_str().unwrap().to_string();
    assert_eq!(queued[0]["hold"], json!(true));
    assert!(queued[0]["last_error"]
        .as_str()
        .is_some_and(|e| e.contains("missing-base-ref")));

    // 2. Editing the task via PATCH /api/tasks/:id clears `last_error` while preserving `hold`.
    let (edit_code, edit_body) = http_call(
        port,
        "PATCH",
        &format!("/api/tasks/{}", task_id),
        Some("last-error-token"),
        Some(&json!({
            "base": "main",
            "no_tick": true
        })),
    );
    assert_eq!(edit_code, 200, "edit failed: {}", edit_body);
    let edit_json: Value = serde_json::from_str(&edit_body).unwrap();
    let edited_task = &edit_json["state"]["queued"][0];
    assert_eq!(edited_task["base"], json!("main"));
    assert_eq!(edited_task["hold"], json!(true));
    assert!(edited_task.get("last_error").is_none());

    // 3. Seed `last_error` on the held task while `syrah` is temporarily locked, then call
    //    `POST /api/tasks/:id/run-now` (`handle_run_task_now`) and verify `hold` and `last_error` are cleared.
    let mut stored_task = ctx.store.find_task(&task_id).unwrap().unwrap();
    stored_task.hold = true;
    stored_task.last_error = Some("Previous spawn error".to_string());
    ctx.store.write_task(&stored_task).unwrap();

    let syrah_wt = list_worktrees(&ctx.git)
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    git_core::worktree::lock_worktree(&ctx.git, &syrah_wt.path, Some("manual-lock")).unwrap();

    let (run_busy_code, run_busy_body) = http_call(
        port,
        "POST",
        &format!("/api/tasks/{}/run-now", task_id),
        Some("last-error-token"),
        None,
    );
    assert_eq!(run_busy_code, 200, "run-now failed: {}", run_busy_body);
    let run_busy_json: Value = serde_json::from_str(&run_busy_body).unwrap();
    let ready_task = &run_busy_json["state"]["queued"][0];
    assert_eq!(ready_task["task_id"], json!(task_id));
    assert_eq!(ready_task["hold"], json!(false));
    assert!(ready_task.get("last_error").is_none());

    // Unlock `syrah`, re-seed `hold = true` and `last_error = Some(...)`, and call `run-now`:
    // the task clears `last_error` and runs to completion on `syrah`.
    git_core::worktree::unlock_worktree(&ctx.git, &syrah_wt.path).unwrap();
    let mut stored_task = ctx.store.find_task(&task_id).unwrap().unwrap();
    stored_task.hold = true;
    stored_task.last_error = Some("Another error before run-now".to_string());
    ctx.store.write_task(&stored_task).unwrap();

    let (run_ok_code, run_ok_body) = http_call(
        port,
        "POST",
        &format!("/api/tasks/{}/run-now", task_id),
        Some("last-error-token"),
        None,
    );
    assert_eq!(run_ok_code, 200, "run-now failed: {}", run_ok_body);
    let run_ok_json: Value = serde_json::from_str(&run_ok_body).unwrap();
    assert_eq!(run_ok_json["state"]["queued"].as_array().unwrap().len(), 0);
    assert_eq!(run_ok_json["state"]["recent"].as_array().unwrap().len(), 1);
    assert_eq!(
        run_ok_json["state"]["recent"][0]["branch"],
        json!("feat/needs-fix")
    );
    assert_eq!(
        run_ok_json["state"]["recent"][0]["status"],
        json!("completed")
    );

    // 4. Enqueue a task targeting `main` (which is checked out in the non-pooled main worktree `my-repo`):
    //    verify `blocked_reason` is exposed on `GET /api/state` and surfaced in `message` on `/api/tick`,
    //    `/api/tasks/:id/run-now`, and `/api/tasks/:id/unhold`, while keeping `hold: false` and `last_error: null`.
    let (enq_main_code, enq_main_body) = http_call(
        port,
        "POST",
        "/api/tasks",
        Some("last-error-token"),
        Some(&json!({
            "title": "Blocked on main",
            "prompt": "Attempt to run on main branch",
            "branch": "main",
            "no_tick": true
        })),
    );
    assert_eq!(enq_main_code, 200, "enqueue main failed: {}", enq_main_body);
    let enq_main_json: Value = serde_json::from_str(&enq_main_body).unwrap();
    let main_queued = &enq_main_json["state"]["queued"][0];
    let main_task_id = main_queued["task_id"].as_str().unwrap().to_string();
    let expected_reason = "branch 'main' is checked out in worktree 'my-repo' (main worktree)";
    assert_eq!(main_queued["hold"], json!(false));
    assert!(main_queued.get("last_error").is_none());
    assert_eq!(main_queued["blocked_reason"], json!(expected_reason));

    let (tick_blocked_code, tick_blocked_body) =
        http_call(port, "POST", "/api/tick", Some("last-error-token"), None);
    assert_eq!(tick_blocked_code, 200);
    let tick_blocked_json: Value = serde_json::from_str(&tick_blocked_body).unwrap();
    assert_eq!(
        tick_blocked_json["message"],
        json!(format!(
            "Task {} could not start: {}",
            main_task_id, expected_reason
        ))
    );
    assert_eq!(
        tick_blocked_json["state"]["queued"][0]["blocked_reason"],
        json!(expected_reason)
    );

    let (run_blocked_code, run_blocked_body) = http_call(
        port,
        "POST",
        &format!("/api/tasks/{}/run-now", main_task_id),
        Some("last-error-token"),
        None,
    );
    assert_eq!(run_blocked_code, 200);
    let run_blocked_json: Value = serde_json::from_str(&run_blocked_body).unwrap();
    assert_eq!(
        run_blocked_json["message"],
        json!(format!(
            "Task {} could not start: {}",
            main_task_id, expected_reason
        ))
    );
    assert_eq!(run_blocked_json["state"]["queued"][0]["hold"], json!(false));
    assert!(run_blocked_json["state"]["queued"][0]
        .get("last_error")
        .is_none());

    let _ = http_call(
        port,
        "POST",
        &format!("/api/tasks/{}/hold", main_task_id),
        Some("last-error-token"),
        None,
    );
    let (unhold_blocked_code, unhold_blocked_body) = http_call(
        port,
        "POST",
        &format!("/api/tasks/{}/unhold", main_task_id),
        Some("last-error-token"),
        None,
    );
    assert_eq!(unhold_blocked_code, 200);
    let unhold_blocked_json: Value = serde_json::from_str(&unhold_blocked_body).unwrap();
    assert!(unhold_blocked_json["message"]
        .as_str()
        .unwrap()
        .contains(&format!(
            "Task {} could not start: {}",
            main_task_id, expected_reason
        )));
}

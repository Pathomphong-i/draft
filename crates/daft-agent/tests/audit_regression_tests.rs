use chrono::{Duration, Utc};
use daft_agent::{
    AgentError, AgentIdentity, AgentLiveness, AgentManager, AgentRegistry, AgentType,
    HeartbeatRecord, HeartbeatSubsystem, MailboxManager, StatusAggregator,
};
use daft_core::index::{IndexEntry, Stage};
use daft_core::init::{init, InitOptions};
use daft_core::Repository;
use daft_dimension::{DimensionManager, DimensionRepository};
use std::collections::HashSet;
use std::fs;
use std::sync::{Arc, Barrier};
use std::thread;
use tempfile::TempDir;

fn setup_repo() -> (TempDir, Arc<Repository>) {
    let tmp = TempDir::new().unwrap();
    let repo_root = tmp.path().join("repo");
    fs::create_dir_all(&repo_root).unwrap();

    init(&repo_root, &InitOptions::default()).unwrap();
    let repo = Arc::new(Repository::open(&repo_root.join(".dft")).unwrap());
    let manager = DimensionManager::new(repo.clone());
    let _ = manager.init();
    (tmp, repo)
}

#[test]
fn test_validate_name_rejects_traversal_reserved_and_invalid_chars() {
    let long_invalid = "a".repeat(129);
    let invalid_names = vec![
        "",
        ".",
        "..",
        ".hidden",
        "..hidden",
        "registry",
        "REGISTRY",
        "global_inbox",
        "GLOBAL_INBOX",
        "broadcast",
        "Broadcast",
        "tmp",
        "new",
        "cur",
        "../evil",
        "a/b",
        "a\\b",
        "/etc",
        "agent\0name",
        "agent:1",
        "agent 1",
        "agent\t1",
        "agent\n1",
        "-leading-dash",
        "_leading_underscore",
        &long_invalid,
    ];

    for bad in invalid_names {
        let res = AgentIdentity::validate_name(bad);
        assert!(
            matches!(res, Err(AgentError::InvalidAgentName(_, _))),
            "Expected InvalidAgentName for {:?}, got {:?}",
            bad,
            res
        );
    }

    let max_valid = "a".repeat(128);
    for good in ["a", "0", "agent-1", "Worker_2.v3", max_valid.as_str()] {
        assert!(
            AgentIdentity::validate_name(good).is_ok(),
            "Expected valid name for {:?}",
            good
        );
    }

    // Verify all subsystem public entrypoints reject invalid names
    let (_tmp, repo) = setup_repo();
    let dft_dir = repo.dft_dir();
    let registry = AgentRegistry::new(dft_dir);
    let heartbeats = HeartbeatSubsystem::new(dft_dir);
    let mailbox = MailboxManager::new(dft_dir);
    let status = StatusAggregator::new(Arc::clone(&repo));

    assert!(matches!(
        registry.register("../evil", AgentType::Ai, vec![]),
        Err(AgentError::InvalidAgentName(_, _))
    ));
    assert!(matches!(
        registry.get("../evil"),
        Err(AgentError::InvalidAgentName(_, _))
    ));
    assert!(matches!(
        registry.assign("../evil", "mainline"),
        Err(AgentError::InvalidAgentName(_, _))
    ));
    assert!(matches!(
        registry.deregister("../evil"),
        Err(AgentError::InvalidAgentName(_, _))
    ));
    assert!(matches!(
        heartbeats.record("../evil", None, None),
        Err(AgentError::InvalidAgentName(_, _))
    ));
    assert!(heartbeats.get("../evil").is_none());
    assert_eq!(heartbeats.liveness("../evil"), AgentLiveness::Offline);
    assert!(matches!(
        mailbox.send("alice", "../evil", "sub", "body"),
        Err(AgentError::InvalidAgentName(_, _))
    ));
    assert!(matches!(
        mailbox.send("alice", "broadcast", "sub", "body"),
        Err(AgentError::InvalidAgentName(_, _))
    ));
    assert!(matches!(
        mailbox.broadcast("../evil", "sub", "body"),
        Err(AgentError::InvalidAgentName(_, _))
    ));
    assert!(matches!(
        mailbox.inbox(Some("../evil"), false),
        Err(AgentError::InvalidAgentName(_, _))
    ));
    assert!(matches!(
        mailbox.mark_read("msg-1", Some("../evil")),
        Err(AgentError::InvalidAgentName(_, _))
    ));
    assert!(matches!(
        mailbox.prune_messages("../evil", 10),
        Err(AgentError::InvalidAgentName(_, _))
    ));
    assert!(matches!(
        status.aggregate(Some("../evil")),
        Err(AgentError::InvalidAgentName(_, _))
    ));
}

#[test]
fn test_mailbox_rejects_traversal_and_returns_message_not_found() {
    let (_tmp, repo) = setup_repo();
    let manager = AgentManager::new(Arc::clone(&repo));
    manager.register("alice", AgentType::Ai, vec![]).unwrap();

    // Invalid message IDs (traversal, dots, separators, empty, too long)
    let too_long_id = "m".repeat(129);
    for bad_id in [
        "",
        "../secret",
        "a/b",
        "a\\b",
        "msg.json",
        "msg..1",
        "msg 1",
        "msg\0id",
        too_long_id.as_str(),
    ] {
        assert!(
            manager.mark_read(bad_id, Some("alice")).is_err(),
            "mark_read must reject invalid message_id {:?}",
            bad_id
        );
        assert!(
            manager.mark_read(bad_id, None).is_err(),
            "global mark_read must reject invalid message_id {:?}",
            bad_id
        );
    }

    // Valid syntax but nonexistent message ID must return MessageNotFound
    assert!(matches!(
        manager.mark_read("msg-does-not-exist-123", Some("alice")),
        Err(AgentError::MessageNotFound(_))
    ));
    assert!(matches!(
        manager.mark_read("msg-does-not-exist-123", None),
        Err(AgentError::MessageNotFound(_))
    ));
}

#[test]
fn test_mailbox_per_agent_broadcast_read_isolation_and_no_resurrection() {
    let (_tmp, repo) = setup_repo();
    let manager = AgentManager::new(Arc::clone(&repo));
    manager.register("sender", AgentType::Ai, vec![]).unwrap();
    manager.register("agent-a", AgentType::Ai, vec![]).unwrap();
    manager.register("agent-b", AgentType::Ai, vec![]).unwrap();

    let bmsg = manager
        .broadcast("sender", "deploy", "Rolling deploy starting")
        .unwrap();

    // Both Agent A and Agent B initially see 1 unread broadcast
    let a_unread_before = manager.read_inbox(Some("agent-a"), true).unwrap();
    let b_unread_before = manager.read_inbox(Some("agent-b"), true).unwrap();
    assert_eq!(a_unread_before.len(), 1);
    assert_eq!(b_unread_before.len(), 1);
    assert_eq!(a_unread_before[0].id, bmsg.id);
    assert!(!a_unread_before[0].read);

    // Agent A marks broadcast as read
    manager.mark_read(&bmsg.id, Some("agent-a")).unwrap();

    // Shared broadcast/new/<id>.json must remain intact for other agents
    let shared_bcast_new = repo
        .dft_dir()
        .join("messages/broadcast/new")
        .join(format!("{}.json", bmsg.id));
    assert!(
        shared_bcast_new.exists(),
        "Per-agent broadcast mark_read must not move shared broadcast/new file"
    );

    // Agent A must see 0 unread messages (no legacy-0 resurrection!)
    let a_unread_after = manager.read_inbox(Some("agent-a"), true).unwrap();
    assert!(
        a_unread_after.is_empty(),
        "Agent A should have 0 unread broadcasts after mark_read, got: {:?}",
        a_unread_after
    );

    // Agent A's full inbox shows the broadcast once with read == true
    let a_all = manager.read_inbox(Some("agent-a"), false).unwrap();
    assert_eq!(a_all.len(), 1);
    assert_eq!(a_all[0].id, bmsg.id);
    assert!(a_all[0].read);

    // Agent B must STILL see the broadcast as unread!
    let b_unread_after = manager.read_inbox(Some("agent-b"), true).unwrap();
    assert_eq!(b_unread_after.len(), 1);
    assert_eq!(b_unread_after[0].id, bmsg.id);
    assert!(!b_unread_after[0].read);

    // Once Agent B marks it read, Agent B also sees 0 unread
    manager.mark_read(&bmsg.id, Some("agent-b")).unwrap();
    assert!(manager
        .read_inbox(Some("agent-b"), true)
        .unwrap()
        .is_empty());
}

#[test]
fn test_mailbox_legacy_timestamp_parsing_cap_and_prune_messages() {
    let (_tmp, repo) = setup_repo();
    let manager = AgentManager::new(Arc::clone(&repo));
    manager.register("sender", AgentType::Ai, vec![]).unwrap();
    manager.register("bob", AgentType::Ai, vec![]).unwrap();

    // Seed global_inbox.json with legacy-only entries using a known RFC3339 timestamp
    let agents_dir = repo.dft_dir().join("agents");
    fs::create_dir_all(&agents_dir).unwrap();
    let legacy_inbox_path = agents_dir.join("global_inbox.json");
    let mut legacy_entries = Vec::new();
    for i in 0..495 {
        legacy_entries.push(serde_json::json!({
            "sender": "legacy-bot",
            "content": format!("historical-{}", i),
            "timestamp": "2024-06-15T12:00:00Z"
        }));
    }
    fs::write(
        &legacy_inbox_path,
        serde_json::to_string_pretty(&legacy_entries).unwrap(),
    )
    .unwrap();

    // Verify RFC3339 timestamp parsing (2024-06-15T12:00:00Z == 1718452800)
    let inbox_legacy = manager.read_inbox(Some("bob"), false).unwrap();
    assert_eq!(inbox_legacy.len(), 495);
    assert_eq!(inbox_legacy[0].timestamp, 1_718_452_800);

    // Send 15 broadcasts -> global_inbox.json must stay capped at 500 entries
    for i in 0..15 {
        manager
            .broadcast("sender", "cap-test", &format!("new-broadcast-{}", i))
            .unwrap();
    }
    let raw_legacy: Vec<serde_json::Value> =
        serde_json::from_str(&fs::read_to_string(&legacy_inbox_path).unwrap()).unwrap();
    assert_eq!(
        raw_legacy.len(),
        500,
        "global_inbox.json must be capped at 500 entries"
    );
    assert_eq!(
        raw_legacy.last().unwrap()["content"].as_str(),
        Some("new-broadcast-14")
    );

    // Test direct maildir cur/ retention pruning
    let mut direct_ids = Vec::new();
    for i in 0..10 {
        let m = manager
            .send_message("sender", "bob", "work", &format!("task-{}", i))
            .unwrap();
        manager.mark_read(&m.id, Some("bob")).unwrap();
        direct_ids.push(m.id);
    }

    let pruned_count = manager.prune_messages("bob", 3).unwrap();
    assert_eq!(pruned_count, 7);

    let bob_cur = repo.dft_dir().join("messages/bob/cur");
    let remaining: HashSet<String> = fs::read_dir(&bob_cur)
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    assert_eq!(remaining.len(), 3);
    for newest_id in &direct_ids[7..10] {
        assert!(
            remaining.contains(&format!("{}.json", newest_id)),
            "Expected newest message {} to be retained in cur/",
            newest_id
        );
    }
}

#[test]
fn test_heartbeat_json_array_legacy_safety_and_backward_clock_skew() {
    let (_tmp, repo) = setup_repo();
    let manager = AgentManager::new(Arc::clone(&repo));

    // Write a JSON array into legacy agents/array-bot.json (previously panicked on index_mut)
    let agents_dir = repo.dft_dir().join("agents");
    fs::create_dir_all(&agents_dir).unwrap();
    fs::write(agents_dir.join("array-bot.json"), b"[1, 2, 3]").unwrap();

    // Must NOT panic and must record heartbeat.json cleanly
    let hb = manager
        .heartbeat("array-bot", Some("mainline"), Some("alive"))
        .unwrap();
    assert_eq!(hb.agent_name, "array-bot");
    assert_eq!(manager.get_liveness("array-bot"), AgentLiveness::Active);

    // Small backward clock skew (e.g. 1-second or 5-second NTP step) stays Active
    let now = 1_700_000_000u64;
    assert_eq!(
        AgentLiveness::evaluate(Some(now + 1), now),
        AgentLiveness::Active,
        "1-second backward clock skew must stay Active"
    );
    assert_eq!(
        AgentLiveness::evaluate(Some(now + 5), now),
        AgentLiveness::Active,
        "5-second backward clock skew must stay Active"
    );
    assert_eq!(
        AgentLiveness::evaluate(Some(now + 30), now),
        AgentLiveness::Active,
        "30-second backward clock skew within tolerance must stay Active"
    );
    assert_eq!(
        AgentLiveness::evaluate(Some(now + 100), now),
        AgentLiveness::Offline,
        "Far-future bogus timestamp beyond skew tolerance must be Offline"
    );
}

#[test]
fn test_registry_concurrent_register_loses_zero_agents_and_detects_corruption() {
    let (_tmp, repo) = setup_repo();
    let manager = Arc::new(AgentManager::new(Arc::clone(&repo)));

    let num_threads = 16;
    let barrier = Arc::new(Barrier::new(num_threads));
    let mut handles = Vec::new();

    for t in 0..num_threads {
        let mgr = Arc::clone(&manager);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            let name = format!("concurrent-agent-{}", t);
            mgr.register(&name, AgentType::Ai, vec!["task".into()])
                .expect("concurrent register must succeed");
        }));
    }

    for h in handles {
        h.join().expect("thread join");
    }

    let list = manager.list().unwrap();
    assert_eq!(
        list.len(),
        num_threads,
        "Expected all {} concurrently registered agents, got {}",
        num_threads,
        list.len()
    );
    let names: HashSet<String> = list.into_iter().map(|a| a.name).collect();
    for t in 0..num_threads {
        assert!(names.contains(&format!("concurrent-agent-{}", t)));
    }

    // Corrupt registry.json must propagate Json error instead of silently wiping
    let reg_path = repo.dft_dir().join("agents/registry.json");
    fs::write(&reg_path, b"{corrupt json").unwrap();
    assert!(matches!(manager.list(), Err(AgentError::Json(_))));
}

#[test]
fn test_registry_preserves_other_agent_heartbeat_and_rejects_traversal_dimension() {
    let (_tmp, repo) = setup_repo();
    let dim_mgr = DimensionManager::new(Arc::clone(&repo));
    dim_mgr.create_dimension("dim-safe", None, None).unwrap();

    let manager = AgentManager::new(Arc::clone(&repo));
    manager.register("agent-a", AgentType::Ai, vec![]).unwrap();

    // Set Agent A's legacy last_heartbeat to an old timestamp (no heartbeat.json)
    let old_ts = "2020-01-01T00:00:00Z";
    let legacy_a_path = repo.dft_dir().join("agents/agent-a.json");
    let mut legacy_a: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&legacy_a_path).unwrap()).unwrap();
    legacy_a["last_heartbeat"] = serde_json::json!(old_ts);
    fs::write(
        &legacy_a_path,
        serde_json::to_string_pretty(&legacy_a).unwrap(),
    )
    .unwrap();
    assert_eq!(manager.get_liveness("agent-a"), AgentLiveness::Offline);

    // Registering Agent B must NOT reset Agent A's last_heartbeat or flip Agent A to Active
    manager.register("agent-b", AgentType::Ai, vec![]).unwrap();
    assert_eq!(manager.get_liveness("agent-a"), AgentLiveness::Offline);
    let legacy_a_after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&legacy_a_path).unwrap()).unwrap();
    assert_eq!(legacy_a_after["last_heartbeat"].as_str(), Some(old_ts));

    // Assigning Agent A to a valid dimension must also preserve its last_heartbeat
    manager.assign("agent-a", "dim-safe").unwrap();
    assert_eq!(manager.get_liveness("agent-a"), AgentLiveness::Offline);
    let legacy_a_assigned: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&legacy_a_path).unwrap()).unwrap();
    assert_eq!(legacy_a_assigned["last_heartbeat"].as_str(), Some(old_ts));
    assert_eq!(legacy_a_assigned["dimension"].as_str(), Some("dim-safe"));

    // Path traversal / absolute path in assign() must be rejected before path join
    assert!(manager.assign("agent-a", "/etc").is_err());
    assert!(manager.assign("agent-a", "../../..").is_err());
    assert!(manager.assign("agent-a", "../dimensions").is_err());
}

#[test]
fn test_registry_deregister_and_prune_stale_clean_disk_state() {
    let (_tmp, repo) = setup_repo();
    let manager = AgentManager::new(Arc::clone(&repo));

    manager
        .register("agent-active", AgentType::Ai, vec![])
        .unwrap();
    manager
        .register("agent-stale", AgentType::Ai, vec![])
        .unwrap();
    manager
        .register("agent-dereg", AgentType::Ai, vec![])
        .unwrap();

    manager
        .heartbeat("agent-active", Some("mainline"), Some("working"))
        .unwrap();
    manager
        .heartbeat("agent-dereg", Some("mainline"), Some("bye"))
        .unwrap();
    manager
        .heartbeat("agent-stale", Some("mainline"), Some("old"))
        .unwrap();

    // Backdate agent-stale's heartbeat.json and legacy JSON by 1 hour
    let old_dt = Utc::now() - Duration::seconds(3600);
    let stale_hb = HeartbeatRecord {
        agent_name: "agent-stale".to_string(),
        timestamp: old_dt.timestamp() as u64,
        timestamp_iso: old_dt.to_rfc3339(),
        pid: 42,
        dimension: Some("mainline".to_string()),
        message: Some("old".to_string()),
    };
    let agents_dir = repo.dft_dir().join("agents");
    fs::write(
        agents_dir.join("agent-stale/heartbeat.json"),
        serde_json::to_string_pretty(&stale_hb).unwrap(),
    )
    .unwrap();
    let mut legacy_stale: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(agents_dir.join("agent-stale.json")).unwrap())
            .unwrap();
    legacy_stale["last_heartbeat"] = serde_json::json!(old_dt.to_rfc3339());
    fs::write(
        agents_dir.join("agent-stale.json"),
        serde_json::to_string_pretty(&legacy_stale).unwrap(),
    )
    .unwrap();

    // Explicit deregister cleans registry.json, <name>.json, <name>/heartbeat.json, and empty dir
    manager.deregister("agent-dereg").unwrap();
    assert!(!agents_dir.join("agent-dereg.json").exists());
    assert!(!agents_dir.join("agent-dereg/heartbeat.json").exists());
    assert!(!agents_dir.join("agent-dereg").exists());
    assert!(matches!(
        manager.get("agent-dereg"),
        Err(AgentError::AgentNotFound(_))
    ));

    // prune_stale removes agent-stale while preserving agent-active
    let pruned = manager.prune_stale(600).unwrap();
    assert_eq!(pruned, vec!["agent-stale".to_string()]);
    assert!(!agents_dir.join("agent-stale.json").exists());
    assert!(!agents_dir.join("agent-stale/heartbeat.json").exists());
    assert!(!agents_dir.join("agent-stale").exists());

    let remaining = manager.list().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].name, "agent-active");
    assert_eq!(manager.get_liveness("agent-active"), AgentLiveness::Active);
}

#[test]
fn test_status_aggregator_detects_same_size_edit_and_filters_conflict_stages() {
    let (_tmp, repo) = setup_repo();
    let main_repo = DimensionRepository::for_dimension(Arc::clone(&repo), "mainline").unwrap();

    // Write "100" to disk and stage it into the index
    let counter_path = main_repo.workdir().join("counter.txt");
    fs::write(&counter_path, b"100").unwrap();
    let blob_100 = repo.cas().write_blob(b"100").unwrap();

    let mut index = main_repo.index().unwrap();
    index.add_entry(IndexEntry::new("counter.txt", blob_100, 0o100644, Stage::Normal, 3).unwrap());
    // Also add non-Normal merge conflict stage entries to ensure they don't duplicate modified paths
    index.add_entry(IndexEntry::new("conflict.txt", blob_100, 0o100644, Stage::Ours, 3).unwrap());
    index.add_entry(IndexEntry::new("conflict.txt", blob_100, 0o100644, Stage::Theirs, 3).unwrap());
    main_repo.write_index(&index).unwrap();

    let manager = AgentManager::new(Arc::clone(&repo));
    manager.register("bot-1", AgentType::Ai, vec![]).unwrap();
    manager.register("bot-2", AgentType::Ai, vec![]).unwrap();

    // Before edit: counter.txt matches blob_100, so modified_files must NOT contain counter.txt
    // and must NOT contain non-Normal conflict.txt entries
    let status_clean = manager.status(None).unwrap();
    assert_eq!(status_clean.total_agents, 2);
    for a in &status_clean.agents {
        assert!(
            !a.modified_files.iter().any(|p| p.contains("counter.txt")),
            "Unmodified counter.txt should not be flagged: {:?}",
            a.modified_files
        );
        assert!(
            !a.modified_files.iter().any(|p| p.contains("conflict.txt")),
            "Non-Normal conflict stages must be filtered out: {:?}",
            a.modified_files
        );
    }

    // Overwrite counter.txt with exact same byte length ("100" -> "200")
    fs::write(&counter_path, b"200").unwrap();

    // Both agents sharing "mainline" must see counter.txt as modified (via cached dimension scan)
    let status_dirty = manager.status(None).unwrap();
    assert_eq!(status_dirty.total_agents, 2);
    for a in &status_dirty.agents {
        assert!(
            a.modified_files.contains(&"counter.txt".to_string()),
            "Same-size edit ('100' -> '200') must be detected as modified, got: {:?}",
            a.modified_files
        );
    }
}

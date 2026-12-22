use hermes_sessions::model::{OwnerKey, Scope, SessionRow};

fn session(
    connection_id: &str,
    profile: &str,
    id: &str,
    pinned: bool,
    last_active: f64,
) -> SessionRow {
    SessionRow {
        connection_id: connection_id.to_string(),
        connection_label: connection_id.to_string(),
        profile: profile.to_string(),
        id: id.to_string(),
        title: format!("title-{id}"),
        source: "desktop".to_string(),
        cwd: "/repo".to_string(),
        started_at: 0.0,
        last_active,
        message_count: 0,
        pinned,
        archived: false,
        hidden: false,
        parent_session_id: None,
        stale: false,
        ..Default::default()
    }
}

#[test]
fn owner_key_is_exact_triple_not_profile_or_id_alone() {
    let a = session("local", "default", "abc", false, 1.0);
    let b = session("local", "other", "abc", false, 1.0);
    let c = session("remote", "default", "abc", false, 1.0);
    assert_ne!(a.owner_key(), b.owner_key());
    assert_ne!(a.owner_key(), c.owner_key());
    assert_eq!(
        a.owner_key(),
        OwnerKey {
            connection_id: "local".to_string(),
            profile: "default".to_string(),
            id: "abc".to_string(),
        }
    );
}

#[test]
fn sort_puts_pinned_first_then_last_active_descending() {
    let mut rows = vec![
        session("local", "default", "old", false, 10.0),
        session("local", "default", "pinned-old", true, 5.0),
        session("local", "default", "new", false, 20.0),
        session("local", "default", "pinned-new", true, 50.0),
    ];
    hermes_sessions::model::sort_sessions(&mut rows);
    let ids: Vec<&str> = rows.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["pinned-new", "pinned-old", "new", "old"]);
}

#[test]
fn scope_all_matches_everything() {
    let s = session("local", "default", "x", false, 1.0);
    assert!(hermes_sessions::model::in_scope(&s, &Scope::All));
}

#[test]
fn scope_source_matches_only_that_connection() {
    let local = session("local", "default", "x", false, 1.0);
    let remote = session("remote", "default", "x", false, 1.0);
    let scope = Scope::Source("local".to_string());
    assert!(hermes_sessions::model::in_scope(&local, &scope));
    assert!(!hermes_sessions::model::in_scope(&remote, &scope));
}

#[test]
fn scope_profile_requires_exact_connection_and_profile() {
    let target = session("local", "default", "x", false, 1.0);
    let wrong_profile = session("local", "other", "x", false, 1.0);
    let wrong_connection = session("remote", "default", "x", false, 1.0);
    let scope = Scope::Profile("local".to_string(), "default".to_string());
    assert!(hermes_sessions::model::in_scope(&target, &scope));
    assert!(!hermes_sessions::model::in_scope(&wrong_profile, &scope));
    assert!(!hermes_sessions::model::in_scope(&wrong_connection, &scope));
}

#[test]
fn search_matches_title_cwd_profile_or_id_case_insensitively() {
    let s = session("local", "Default", "fixture-id", false, 1.0);
    assert!(hermes_sessions::model::matches_search(&s, "FIXTURE"));
    assert!(hermes_sessions::model::matches_search(&s, "default"));
    assert!(hermes_sessions::model::matches_search(&s, "/repo"));
    assert!(hermes_sessions::model::matches_search(
        &s,
        "title-fixture-id"
    ));
    assert!(!hermes_sessions::model::matches_search(&s, "nope"));
}

#[test]
fn search_empty_query_matches_everything() {
    let s = session("local", "default", "x", false, 1.0);
    assert!(hermes_sessions::model::matches_search(&s, ""));
}

#[test]
fn merge_sessions_dedupes_by_exact_owner_key_and_resorts() {
    let mut existing = vec![session("local", "default", "a", false, 1.0)];
    let incoming = vec![
        session("local", "default", "a", true, 1.0),
        session("local", "default", "b", false, 2.0),
    ];
    hermes_sessions::model::merge_sessions(&mut existing, incoming);
    assert_eq!(existing.len(), 2);
    let a = existing.iter().find(|s| s.id == "a").unwrap();
    assert!(
        a.pinned,
        "merge must replace stale row with fresh data for same owner key"
    );
}

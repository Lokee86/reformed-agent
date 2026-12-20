use super::*;

fn scope_set(items: &[GrantScope]) -> BTreeSet<GrantScope> {
    items.iter().copied().collect()
}

fn str_set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn root_creation_authorization_expiry_and_revocation_boundaries() {
    assert_eq!(
        AuthGrant::new_root("g0", BTreeSet::new(), None, 1, 1, 1000, 100),
        Err(GrantError::EmptyScopes)
    );
    assert_eq!(
        AuthGrant::new_root(
            "g0",
            scope_set(&[GrantScope::SessionRead]),
            None,
            1,
            1,
            100,
            100
        ),
        Err(GrantError::Expired)
    );

    let root = AuthGrant::new_root(
        "root-1",
        scope_set(&[GrantScope::SessionRead, GrantScope::SessionWrite]),
        Some(str_set(&["s1", "s2"])),
        2,
        2,
        1000,
        100,
    )
    .expect("root");

    assert_eq!(root.grant_id(), "root-1");
    assert_eq!(root.parent_grant_id(), None);
    assert_eq!(root.scopes().len(), 2);
    assert!(root.allowed_sessions().is_some());
    assert_eq!(root.revocation_generation(), 2);
    assert_eq!(root.max_delegation_depth(), 2);
    assert_eq!(root.expires_at_ms(), 1000);

    assert!(root
        .authorize(GrantScope::SessionRead, Some("s1"), 999, 2)
        .is_ok());
    assert_eq!(
        root.authorize(GrantScope::SessionRead, Some("s1"), 1000, 2),
        Err(GrantError::Expired)
    );
    // Both stale (< active) and future (> active) generations fail closed.
    assert_eq!(
        root.authorize(GrantScope::SessionRead, Some("s1"), 500, 3),
        Err(GrantError::Revoked {
            grant_gen: 2,
            active_gen: 3,
        })
    );
    assert_eq!(
        root.authorize(GrantScope::SessionRead, Some("s1"), 500, 1),
        Err(GrantError::Revoked {
            grant_gen: 2,
            active_gen: 1,
        })
    );
    assert_eq!(
        root.authorize(GrantScope::GatewayAdmin, Some("s1"), 500, 2),
        Err(GrantError::UnauthorizedScope(GrantScope::GatewayAdmin))
    );
    assert_eq!(
        root.authorize(GrantScope::SessionRead, Some("s3"), 500, 2),
        Err(GrantError::UnauthorizedSession("s3".into()))
    );
    assert_eq!(
        root.authorize(GrantScope::SessionRead, None, 500, 2),
        Err(GrantError::UnauthorizedSession("<unspecified>".into()))
    );

    let any_sess = AuthGrant::new_root(
        "any-1",
        scope_set(&[GrantScope::PolicyRead]),
        None,
        1,
        1,
        1000,
        100,
    )
    .expect("any");
    assert!(any_sess
        .authorize(GrantScope::PolicyRead, None, 200, 1)
        .is_ok());
    assert!(any_sess
        .delegate(
            DelegateRequest {
                grant_id: "any-child".into(),
                scopes: scope_set(&[GrantScope::PolicyRead]),
                allowed_sessions: Some(str_set(&["s1"])),
                max_delegation_depth: 0,
                expires_at_ms: 500,
            },
            200,
            1,
        )
        .is_ok());
}

#[test]
fn delegation_enforces_strict_narrowing_and_rejects_widening() {
    let root = AuthGrant::new_root(
        "root-1",
        scope_set(&[GrantScope::SessionRead, GrantScope::SessionWrite]),
        Some(str_set(&["s1", "s2"])),
        1,
        1,
        1000,
        100,
    )
    .expect("root");

    assert_eq!(
        root.delegate(
            DelegateRequest {
                grant_id: "c1".into(),
                scopes: scope_set(&[GrantScope::SessionRead, GrantScope::GatewayAdmin]),
                allowed_sessions: Some(str_set(&["s1"])),
                max_delegation_depth: 0,
                expires_at_ms: 900,
            },
            200,
            1,
        ),
        Err(GrantError::ScopeWidening(GrantScope::GatewayAdmin))
    );
    assert_eq!(
        root.delegate(
            DelegateRequest {
                grant_id: "c2".into(),
                scopes: scope_set(&[GrantScope::SessionRead]),
                allowed_sessions: Some(str_set(&["s1"])),
                max_delegation_depth: 0,
                expires_at_ms: 1001,
            },
            200,
            1,
        ),
        Err(GrantError::ExpiryWidening {
            requested_ms: 1001,
            parent_ms: 1000,
        })
    );
    assert_eq!(
        root.delegate(
            DelegateRequest {
                grant_id: "c3".into(),
                scopes: scope_set(&[GrantScope::SessionRead]),
                allowed_sessions: Some(str_set(&["s1"])),
                max_delegation_depth: 0,
                expires_at_ms: 200,
            },
            200,
            1,
        ),
        Err(GrantError::Expired)
    );
    assert_eq!(
        root.delegate(
            DelegateRequest {
                grant_id: "c4".into(),
                scopes: BTreeSet::new(),
                allowed_sessions: Some(str_set(&["s1"])),
                max_delegation_depth: 0,
                expires_at_ms: 500,
            },
            200,
            1,
        ),
        Err(GrantError::EmptyScopes)
    );
    assert_eq!(
        root.delegate(
            DelegateRequest {
                grant_id: "c5".into(),
                scopes: scope_set(&[GrantScope::SessionRead]),
                allowed_sessions: None,
                max_delegation_depth: 0,
                expires_at_ms: 500,
            },
            200,
            1,
        ),
        Err(GrantError::SessionWidening("*".into()))
    );
    assert_eq!(
        root.delegate(
            DelegateRequest {
                grant_id: "c6".into(),
                scopes: scope_set(&[GrantScope::SessionRead]),
                allowed_sessions: Some(str_set(&["s1", "s3"])),
                max_delegation_depth: 0,
                expires_at_ms: 500,
            },
            200,
            1,
        ),
        Err(GrantError::SessionWidening("s3".into()))
    );
    // Excessive requested depth is explicitly rejected rather than silently clamped.
    assert_eq!(
        root.delegate(
            DelegateRequest {
                grant_id: "c7".into(),
                scopes: scope_set(&[GrantScope::SessionRead]),
                allowed_sessions: Some(str_set(&["s1"])),
                max_delegation_depth: 5,
                expires_at_ms: 800,
            },
            200,
            1,
        ),
        Err(GrantError::DelegationDepthWidening {
            requested: 5,
            max_allowed: 0,
        })
    );

    let child = root
        .delegate(
            DelegateRequest {
                grant_id: "child-1".into(),
                scopes: scope_set(&[GrantScope::SessionRead]),
                allowed_sessions: Some(str_set(&["s1"])),
                max_delegation_depth: 0,
                expires_at_ms: 800,
            },
            200,
            1,
        )
        .expect("child");
    assert_eq!(child.parent_grant_id(), Some("root-1"));
    assert_eq!(child.max_delegation_depth(), 0);
    assert!(child
        .authorize(GrantScope::SessionRead, Some("s1"), 799, 1)
        .is_ok());

    assert_eq!(
        child.delegate(
            DelegateRequest {
                grant_id: "grandchild".into(),
                scopes: scope_set(&[GrantScope::SessionRead]),
                allowed_sessions: Some(str_set(&["s1"])),
                max_delegation_depth: 0,
                expires_at_ms: 700,
            },
            200,
            1,
        ),
        Err(GrantError::DelegationDepthExhausted)
    );

    for e in [
        GrantError::EmptyScopes,
        GrantError::ScopeWidening(GrantScope::PolicyRead),
        GrantError::SessionWidening("s".into()),
        GrantError::ExpiryWidening {
            requested_ms: 2,
            parent_ms: 1,
        },
        GrantError::DelegationDepthExhausted,
        GrantError::DelegationDepthWidening {
            requested: 2,
            max_allowed: 1,
        },
        GrantError::Expired,
        GrantError::Revoked {
            grant_gen: 1,
            active_gen: 2,
        },
        GrantError::UnauthorizedScope(GrantScope::ToolApprove),
        GrantError::UnauthorizedSession("s".into()),
    ] {
        assert!(!e.to_string().is_empty());
    }
}

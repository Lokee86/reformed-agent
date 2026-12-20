mod kept_code_index {
    use super::coverage_agent_loop::base_cfg;
    use super::*;
    use crate::code_index::CodeIndexConfig;

    /// A turn's agent takes the index an earlier agent for the same folder filled, and its next
    /// refresh reads only the changed file; an index for another folder is not taken, and an
    /// agent with code indexing off keeps none.
    #[test]
    fn an_agent_reuses_a_kept_code_index_only_for_its_own_folder() {
        let _lock = env_test_lock();
        let home = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let source = folder.path().join("lib.rs");
        std::fs::write(&source, "fn before() {}\n").unwrap();
        std::fs::write(folder.path().join("other.rs"), "fn other() {}\n").unwrap();
        let _cwd = EnvVarGuard::set("TERMINAL_CWD", folder.path().to_str().unwrap());
        let cfg = AgentConfig {
            code_index_enabled: true,
            ..base_cfg(home.path())
        };
        let agent = |cfg: &AgentConfig| {
            AgentLoop::new(
                cfg.clone(),
                Arc::new(ToolRegistry::new()),
                Arc::new(DummyProvider),
            )
        };

        let kept = agent(&cfg).reuse_code_index(None).unwrap();
        assert_eq!(kept.lock().unwrap().ensure_fresh().files_read, 2);

        std::fs::write(&source, "fn after_change() {}\n").unwrap();
        let reused = agent(&cfg)
            .reuse_code_index(Some(Arc::clone(&kept)))
            .unwrap();
        assert!(Arc::ptr_eq(&reused, &kept));
        // Expired by the reuse, so refreshed at once though the last refresh was just now.
        let stats = reused.lock().unwrap().ensure_fresh();
        assert_eq!((stats.files_scanned, stats.files_read), (2, 1));
        let map = reused.lock().unwrap().render_repo_map(None, None);
        assert!(map.contains("after_change") && !map.contains("before"), "{map}");

        let elsewhere = Arc::new(Mutex::new(CodeIndex::new(
            home.path(),
            CodeIndexConfig::from_env(),
        )));
        let own = agent(&cfg).reuse_code_index(Some(elsewhere)).unwrap();
        assert!(!Arc::ptr_eq(&own, &kept));
        assert_eq!(own.lock().unwrap().workspace_root(), folder.path());

        // In use by another agent's refresh: not waited for.
        let busy = kept.lock().unwrap();
        let own = agent(&cfg).reuse_code_index(Some(Arc::clone(&kept))).unwrap();
        assert!(!Arc::ptr_eq(&own, &kept));
        drop(busy);

        let off = AgentConfig {
            code_index_enabled: false,
            ..cfg
        };
        assert!(agent(&off).reuse_code_index(Some(kept)).is_none());
    }
}

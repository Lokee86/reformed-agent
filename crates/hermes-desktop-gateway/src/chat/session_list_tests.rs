use std::sync::Arc;

use serde_json::Map;

use super::super::{Chat, Conn, Origin, Request};
use super::list;

/// Every connection that passed the credential and `Origin` checks may list, wherever its client
/// is: the decision the module states, so that narrowing it is a change a test shows.
#[test]
fn every_origin_may_list() {
    let home = tempfile::tempdir().unwrap();
    hermes_agent::SessionPersistence::new(home.path())
        .persist_session("one", &[], None, Some("cli"), None, None)
        .unwrap();
    let config = hermes_config::load_config(home.path().to_str()).unwrap();
    let chat = Arc::new(Chat::new(config));
    let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for origin in [Origin::Local, Origin::Webapp, Origin::Remote] {
        let mut conn = Conn::new(1, outbox.clone(), false);
        conn.origin = origin;
        let request = Request {
            chat: Arc::clone(&chat),
            conn,
            params: Map::new(),
        };
        let page = runtime.block_on(list(request)).unwrap();
        assert_eq!(page["sessions"][0]["id"], "one", "{origin:?}");
    }
}

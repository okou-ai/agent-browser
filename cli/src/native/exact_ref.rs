//! Read-only snapshot identities. Interactive ref resolution can recover by
//! role and name, which would silently bind an action to a different node.
use serde_json::{json, Value};

use super::actions::DaemonState;
use super::cdp::client::CdpClient;
use super::element::{resolve_frame_session, RefMap};

fn bounded_id(id: &str) -> Option<&str> {
    (!id.is_empty()
        && id.len() <= 512
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then_some(id)
}

fn snapshot_node<'a>(refs: &'a RefMap, page: &str, token: &str) -> Option<(i64, Option<&'a str>)> {
    let id = crate::validation::snapshot_ref_id(token)?;
    let entry = refs.get(id)?;
    let node = entry.backend_node_id.filter(|id| *id > 0)?;
    let frame = entry.frame_id.as_deref();
    (refs.durable_ref(page, frame, node)? == id).then_some((node, frame))
}

/// Fail closed on missing snapshot identity, changed ownership, or CDP errors.
/// Only the bounded identifiers below leave the daemon.
pub(super) async fn lookup(state: &DaemonState, cmd: &Value) -> Option<Value> {
    let browser = state.browser.as_ref()?;
    if browser.is_direct_page_connection() || state.pending_dialog.is_some() {
        return None;
    }
    let client = &browser.client;
    let page = browser.active_session_id().ok()?;
    let target = bounded_id(browser.active_target_id().ok()?)?;
    let refs = &state.ref_map;
    let (node, frame) = snapshot_node(refs, page, cmd["ref"].as_str()?)?;
    let session = resolve_frame_session(frame, page, &state.iframe_sessions);
    let page_loader = bounded_id(refs.document_loader(page, None, page)?)?;
    let page_tree = client
        .send_command_no_params("Page.getFrameTree", Some(page))
        .await
        .ok()?;
    let root = &page_tree["frameTree"]["frame"];
    let root_id = root["id"].as_str()?;
    if root["loaderId"] != page_loader {
        return None;
    }
    let mut result =
        json!({"pageTargetId":target, "pageLoaderId":page_loader, "backendNodeId":node});
    if let Some(frame) = frame {
        let frame = bounded_id(frame)?;
        let loader = bounded_id(refs.document_loader(page, Some(frame), session)?)?;
        // A remote child's own tree starts at that child. Its parent still has
        // to be this page's root, just like an in-process direct child.
        let remote_tree;
        let child = if session == page {
            &page_tree["frameTree"]["childFrames"]
                .as_array()?
                .iter()
                .find(|tree| tree["frame"]["id"] == frame)?["frame"]
        } else {
            remote_tree = client
                .send_command_no_params("Page.getFrameTree", Some(session))
                .await
                .ok()?;
            &remote_tree["frameTree"]["frame"]
        };
        if child["id"] != frame || child["parentId"] != root_id || child["loaderId"] != loader {
            return None;
        }
        result["childFrame"] = json!({"frameId":frame, "loaderId":loader});
    }
    verify_node(client, session, frame.unwrap_or(root_id), node).await?;
    Some(result)
}

/// A resolved backend node may be detached or adopted into another document.
/// Check membership in the expected frame's isolated world, away from page JS.
async fn verify_node(client: &CdpClient, session: &str, frame: &str, node: i64) -> Option<()> {
    let world = client
        .send_command(
            "Page.createIsolatedWorld",
            Some(json!({
                "frameId":frame, "worldName":"agent-browser-exact-ref"
            })),
            Some(session),
        )
        .await
        .ok()?;
    let resolved = client
        .send_command(
            "DOM.resolveNode",
            Some(json!({
                "backendNodeId":node, "executionContextId":world["executionContextId"].as_i64()?
            })),
            Some(session),
        )
        .await
        .ok()?;
    let object = resolved["object"]["objectId"].as_str()?;
    let check = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(json!({
                "objectId": object,
                "functionDeclaration": "function() { return this.isConnected && this.ownerDocument === document; }",
                "returnByValue": true
            })),
            Some(session),
        )
        .await;
    let _ = client
        .send_command(
            "Runtime.releaseObject",
            Some(json!({"objectId":object})),
            Some(session),
        )
        .await;
    (check.ok()?["result"]["value"] == true).then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_ref_needs_a_positive_node_and_its_current_snapshot_binding() {
        let mut refs = RefMap::new();
        refs.add_selector("e1".into(), "input".into(), "textbox", "Name", None);
        assert!(snapshot_node(&refs, "page", "@e1").is_none());
        refs.add_exact_backend_node("e1".into(), 42);
        assert!(snapshot_node(&refs, "page", "@e1").is_none());
        refs.observe_document("page", None, "page", Some("original"));
        refs.add_with_frame("e3".into(), Some(0), "button", "Submit", None, None);
        refs.remember_durable_ref("page", None, 0, "e3");
        assert!(snapshot_node(&refs, "page", "@e3").is_none());
        refs.remember_durable_ref("page", None, 42, "e2");
        assert!(snapshot_node(&refs, "page", "@e1").is_none());
        refs.remember_durable_ref("page", None, 42, "e1");
        refs.add("e1".into(), Some(42), "textbox", "Name", None);
        assert_eq!(snapshot_node(&refs, "page", "@e1"), Some((42, None)));
        assert!(snapshot_node(&refs, "other", "@e1").is_none());
        assert!(refs.document_loader("page", None, "changed").is_none());
        refs.observe_document("page", None, "page", None);
        assert!(refs.document_loader("page", None, "page").is_none());
        assert!(snapshot_node(&refs, "page", "@e1").is_none());
    }

    #[test]
    fn identity_fields_are_bounded() {
        assert!(bounded_id("").is_none());
        assert!(bounded_id(&"x".repeat(513)).is_none());
        assert!(bounded_id("ws://localhost").is_none());
        assert!(bounded_id("123a-b_C").is_some());
    }
}

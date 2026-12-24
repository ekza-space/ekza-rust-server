//! Only pinned Hub renditions can be placed through the catalogue. Price,
//! purchase state and equipment rights never come from a player packet.
use super::{ekza, ClientsState};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::OnceLock;

#[derive(Deserialize)]
struct Pack {
    items: Vec<Prop>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Prop {
    id: String,
    sha256: String,
    price_minor: u64,
}
fn catalogue() -> &'static [Prop] {
    static PACK: OnceLock<Pack> = OnceLock::new();
    &PACK
        .get_or_init(|| {
            serde_json::from_str(include_str!("room-props.json")).expect("Reviewed prop catalogue")
        })
        .items
}
pub(super) fn valid(id: &str) -> bool {
    catalogue().iter().any(|p| p.id == id)
}

fn entitled(prop: &Prop, grants: &Value) -> bool {
    prop.price_minor == 0
        || grants.as_array().is_some_and(|items| {
            items
                .iter()
                .any(|row| row["id"] == prop.id && row["sha256"] == prop.sha256)
        })
}

pub(super) async fn library(
    state: &ClientsState,
    socket: &str,
) -> Result<Vec<String>, ekza::Failure> {
    let account = state
        .inner
        .read()
        .await
        .get(socket)
        .and_then(|c| c.ekza.session.as_ref()?.get("account")?.get("id")?.as_str())
        .map(str::to_owned)
        .ok_or(ekza::Failure(401, "Sign in to Ekza Hub."))?;
    let reply = ekza::account_request(
        state,
        socket,
        "/v1/account/space/props",
        json!({"accountId":account}),
    )
    .await?;
    if reply["accountId"] != account || !reply["items"].is_array() {
        return Err(ekza::Failure(502, "Invalid Ekza placement library."));
    }
    Ok(catalogue()
        .iter()
        .filter(|p| p.price_minor > 0 && entitled(p, &reply["items"]))
        .map(|p| p.id.clone())
        .collect())
}

// Check again on every paid placement, including copies and stale tabs.
// A failed or unavailable Registry must never block an entirely free layout.
pub(super) async fn allow(state: &ClientsState, socket: &str, ids: Vec<&str>) -> bool {
    let mut paid = Vec::new();
    for id in ids {
        let Some(item) = catalogue().iter().find(|p| p.id == id) else {
            return false;
        };
        if item.price_minor > 0 {
            paid.push(id);
        }
    }
    if paid.is_empty() {
        return true;
    }
    library(state, socket).await.is_ok_and(|licenses| {
        paid.iter()
            .all(|id| licenses.iter().any(|owned| owned == id))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn charged_placement_needs_the_exact_rendition() {
        let mut prop = Prop {
            id: "fixture".into(),
            sha256: "a".repeat(64),
            price_minor: 100,
        };
        for spoof in [
            Value::Null,
            json!([{"id":"fixture","paid":true}]),
            json!([{"id":"fixture","sha256":"b".repeat(64)}]),
            json!([{"id":"other","sha256":prop.sha256}]),
        ] {
            assert!(!entitled(&prop, &spoof));
        }
        assert!(entitled(
            &prop,
            &json!([{"id":"fixture","sha256":prop.sha256}])
        ));
        prop.price_minor = 0;
        assert!(entitled(&prop, &Value::Null));
        assert!(valid("cloud-sofa"));
        assert!(!valid("https://unknown.test"));
    }
}

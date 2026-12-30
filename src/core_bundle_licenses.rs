//! Public License availabilities are discovery edges, not account rights.
//! A singleton big:product:sku on the target names a possible source, not
//! vice versa. Never flatten a conjunction, union full SKUs, or follow chains.
use super::{pc_member, product_id, refs};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn sku_id(id: &str) -> bool {
    id.len() == 4
        && id
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn single_full(product: &Value) -> Option<&Value> {
    let rows = product["DisplaySkuAvailabilities"]
        .as_array()
        .filter(|v| v.len() <= 64)?;
    let mut full = None;
    for row in rows {
        let sku = &row["Sku"];
        let props = &sku["Properties"];
        // Only skip rows the package resolver cannot select either.
        if props["IsTrial"] == true || props["IsPreOrder"] == true {
            continue;
        }
        if full.is_some()
            || sku["SkuType"] != "full"
            || !sku_id(sku["SkuId"].as_str()?)
            || !props.is_object()
            || ["IsTrial", "IsPreOrder", "IsDemo"]
                .iter()
                .any(|k| props.get(k).is_some_and(|v| v != false))
        {
            return None;
        }
        full = Some(row);
    }
    full
}

pub(super) fn annotate(card: &mut Value, product: &Value, market: &str) {
    let wrapper = card["ownedBundleRefs"].is_array();
    if wrapper {
        // The parent proof names a product, not a SKU. Respect any explicit
        // child SKU constraint across all full editions, even on legacy edges.
        for row in product["DisplaySkuAvailabilities"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let props = &row["Sku"]["Properties"];
            if row["Sku"]["SkuType"] != "full"
                || props["IsTrial"] == true
                || props["IsDemo"] == true
                || props["IsPreOrder"] == true
            {
                continue;
            }
            for edge in props["BundledSkus"].as_array().into_iter().flatten() {
                if let (Some(child), Some(required)) = (edge["BigId"].as_str(), edge.get("SkuId")) {
                    let valid = required.as_str().is_some_and(sku_id)
                        && card["memberSkus"].get(child).is_none_or(|v| v == required);
                    card["memberSkus"][child] = if valid { required.clone() } else { Value::Null };
                }
            }
        }
    }
    if !wrapper && !pc_member(card) {
        return;
    }
    let Some(row) = single_full(product) else {
        return;
    };
    let sku = &row["Sku"]["SkuId"];
    card["fullSku"] = sku.clone();
    let own = &product["ProductId"];
    let mut hints = Vec::new();
    for a in row["Availabilities"]
        .as_array()
        .into_iter()
        .flatten()
        .take(128)
    {
        let contains = |field: &str, value: &str| {
            a[field]
                .as_array()
                .is_some_and(|xs| xs.iter().any(|x| x == value))
        };
        if a["SkuId"] != *sku || !contains("Actions", "License") || !contains("Markets", market) {
            continue;
        }
        let conditions = &a["Conditions"];
        let platforms = &conditions["ClientConditions"]["AllowedPlatforms"];
        let allows = |name: &str| {
            platforms
                .as_array()
                .is_some_and(|xs| xs.iter().any(|x| x["PlatformName"] == name))
        };
        let desktop = allows("Windows.Desktop");
        if !desktop && !(wrapper && allows("Windows.Xbox")) {
            continue;
        }
        let date = |key: &str| conditions[key].as_str()?.parse::<DateTime<Utc>>().ok();
        let (Some(start), Some(end)) = (date("StartDate"), date("EndDate")) else {
            continue;
        };
        if start >= end {
            continue;
        }
        for clause in a["LicensingData"]["SatisfyingEntitlementKeys"]
            .as_array()
            .into_iter()
            .flatten()
            .take(256)
        {
            let Some([key]) = clause["EntitlementKeys"].as_array().map(Vec::as_slice) else {
                continue;
            };
            let Some((id, source_sku)) = key
                .as_str()
                .and_then(|k| k.strip_prefix("big:"))
                .and_then(|k| k.split_once(':'))
            else {
                continue;
            };
            if id == own || !product_id(id) || !sku_id(source_sku) {
                continue;
            }
            if hints.len() == 128 {
                return;
            }
            hints.push(json!([
                id,
                source_sku,
                desktop,
                start.to_rfc3339(),
                end.to_rfc3339()
            ]));
        }
    }
    if !hints.is_empty() {
        card["licenseHints"] = Value::Array(hints);
    }
}

fn hints(
    card: &Value,
    desktop: bool,
    now: DateTime<Utc>,
) -> impl Iterator<Item = (&str, &str, DateTime<Utc>)> {
    card["licenseHints"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(move |hint| {
            let start = hint[3].as_str()?.parse::<DateTime<Utc>>().ok()?;
            let end = hint[4].as_str()?.parse::<DateTime<Utc>>().ok()?;
            if (desktop && hint[2] != true) || now < start || now >= end {
                return None;
            }
            Some((hint[0].as_str()?, hint[1].as_str()?, end))
        })
}

pub(super) fn sources(card: &Value, now: DateTime<Utc>) -> impl Iterator<Item = &str> {
    hints(card, true, now).map(|(id, _, _)| id)
}

fn accepts(
    target: &Value,
    source: &Value,
    desktop: bool,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    hints(target, desktop, now)
        .filter(|(id, sku, _)| source["productId"] == *id && source["fullSku"] == *sku)
        .map(|(_, _, end)| end)
        .max()
}

// Fetch at most one hop. Neither a related product nor a matching display
// name is enough to substitute a different bundle for the purchased root.
pub(super) fn peers<'a>(roots: &[&'a Value], now: DateTime<Utc>) -> BTreeSet<&'a str> {
    roots
        .iter()
        .filter(|root| root["ownedBundleRefs"].is_array())
        .flat_map(|root| hints(root, false, now).map(|(id, _, _)| id))
        .collect()
}

pub(super) fn forward_matches(via: &Value, child: &Value) -> bool {
    let Some(id) = child["productId"].as_str() else {
        return false;
    };
    refs(via, "ownedBundleRefs").any(|x| x == id)
        && via["memberSkus"]
            .get(id)
            .is_none_or(|sku| sku.is_string() && child["fullSku"] == *sku)
}

pub(super) fn linked(root: &Value, peer: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if !root["ownedBundleRefs"].is_array()
        || !peer["ownedBundleRefs"].is_array()
        || root["productId"] == peer["productId"]
    {
        return None;
    }
    Some(accepts(root, peer, false, now)?.min(accepts(peer, root, true, now)?))
}

pub(super) fn member_until(
    root: &Value,
    via: &Value,
    child: &Value,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if !forward_matches(via, child) {
        return None;
    }
    let end = accepts(child, root, true, now)?;
    if root["productId"] == via["productId"] {
        return Some(end);
    }
    Some(
        end.min(linked(root, via, now)?)
            .min(accepts(child, via, true, now)?),
    )
}

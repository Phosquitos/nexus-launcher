//! A verified purchase of a bundle can offer an exact standalone PC member
//! for installation. This is not a direct entitlement, nor a content key.
use crate::core_entitlements::{product_id, LibraryProof};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    io,
};

const MAX_MEMBERS: usize = 24;
#[path = "core_bundle_licenses.rs"]
mod licenses;

/// Extract strict forward edges. Ownership is reported per product, not per
/// SKU; accept an edge only if all full SKUs of this wrapper agree on it.
fn forward(product: &Value) -> Option<(Vec<String>, bool)> {
    let ordinary = |props: &Value| {
        props.is_object()
            && ["IsTrial", "IsDemo", "IsPreOrder"]
                .iter()
                .all(|k| props.get(k).is_none_or(|v| v == false))
    };
    if !matches!(product["ProductType"].as_str(), Some("Game" | "Bundle"))
        || !ordinary(&product["Properties"])
    {
        return None;
    }
    let own = product["ProductId"].as_str()?;
    let mut common: Option<BTreeSet<String>> = None;
    let mut single = true;
    for row in product["DisplaySkuAvailabilities"]
        .as_array()
        .filter(|r| r.len() <= 64)?
    {
        let sku = &row["Sku"];
        let props = &sku["Properties"];
        let kind = sku["SkuType"].as_str()?;
        if matches!(kind, "trial" | "demo")
            || ["IsTrial", "IsDemo", "IsPreOrder"]
                .iter()
                .any(|k| props[k] == true)
        {
            continue;
        }
        if kind != "full"
            || !ordinary(props)
            || !matches!(props.get("Packages"), Some(Value::Null) | None)
                && !props["Packages"].as_array().is_some_and(Vec::is_empty)
        {
            return None;
        }
        let mut members = BTreeSet::new();
        for edge in props["BundledSkus"]
            .as_array()
            .filter(|r| !r.is_empty() && r.len() <= 128)?
        {
            let id = edge["BigId"]
                .as_str()
                .filter(|id| product_id(id) && *id != own)?;
            members.insert(id.to_owned());
        }
        single &= members.len() == 1;
        common = Some(match common {
            Some(old) => old.intersection(&members).cloned().collect(),
            None => members,
        });
    }
    common
        .filter(|ids| !ids.is_empty())
        .map(|ids| (ids.into_iter().collect(), single))
}

pub(super) fn annotate(card: &mut Value, product: &Value, market: &str) {
    let Some(regions) = product["MarketProperties"]
        .as_array()
        .filter(|r| r.len() <= 64)
    else {
        return;
    };
    let mut matching = regions.iter().filter(|r| {
        r["Markets"]
            .as_array()
            .is_some_and(|markets| markets.iter().any(|m| m == market))
    });
    let Some(region) = matching.next() else {
        return;
    };
    if matching.next().is_some() {
        return;
    }
    if let Some((members, single)) = forward(product) {
        if single && members.len() == 1 {
            card["singlePcBaseCandidate"] = members[0].clone().into();
        }
        card["ownedBundleRefs"] = json!(members);
    }
    licenses::annotate(card, product, market);
    // Reverse relationships only discover which owned product to inspect.
    let Some(related) = region["RelatedProducts"]
        .as_array()
        .filter(|r| r.len() <= 256)
    else {
        return;
    };
    let parents: BTreeSet<_> = related
        .iter()
        .filter(|r| r["RelationshipType"] == "Bundle")
        .filter_map(|r| {
            r["RelatedProductId"]
                .as_str()
                .filter(|id| product_id(id) && product["ProductId"] != *id)
        })
        .collect();
    if !parents.is_empty() && parents.len() <= MAX_MEMBERS {
        card["bundleParents"] = json!(parents);
    }
}

fn refs<'a>(card: &'a Value, key: &str) -> impl Iterator<Item = &'a str> {
    card[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().filter(|id| product_id(id)))
}
fn pc_member(card: &Value) -> bool {
    card["productType"] == "Game"
        && card["packageFormat"] == "MSIXVC"
        && card["installability"] == "supported"
        && card["publicOffer"]["blocked"] != true
}
/// An unlicensed edition never becomes owned. Expose a separate link to the
/// one included standalone game only when that exact base has a current
/// Game Pass entitlement. Starting the install sends the base ID, not the
/// wrapper or any add-ons it might advertise.
pub(crate) fn subscription_base_routes(
    proof: &LibraryProof,
    offers: &[&str],
    now: DateTime<Utc>,
    fetch: impl Fn(&[&str], &str) -> io::Result<Vec<Value>>,
) -> io::Result<HashMap<String, (String, DateTime<Utc>)>> {
    if proof.expiry <= now
        || offers.is_empty()
        || offers.len() > MAX_MEMBERS
        || !proof
            .entries
            .values()
            .any(|(kind, expiry)| *kind == "gamepass" && *expiry > now)
    {
        return Ok(HashMap::new());
    }
    let rows = fetch(offers, &proof.market)?;
    let possible = rows
        .iter()
        .filter_map(|row| {
            let id = row["productId"]
                .as_str()
                .filter(|id| offers.contains(id) && !proof.entries.contains_key(*id))?;
            if row["publicOffer"]["blocked"] == true {
                return None;
            }
            let base = row["singlePcBaseCandidate"]
                .as_str()
                .filter(|base| *base != id && product_id(base))?;
            let (kind, expiry) = proof
                .entries
                .get(base)
                .filter(|(kind, expiry)| *kind == "gamepass" && *expiry > now)?;
            let _ = kind;
            Some((id, base, (*expiry).min(proof.expiry)))
        })
        .collect::<Vec<_>>();
    let ids = possible
        .iter()
        .map(|(_, base, _)| *base)
        .collect::<BTreeSet<_>>();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let bases = fetch(&ids.into_iter().collect::<Vec<_>>(), &proof.market)?;
    Ok(possible
        .into_iter()
        .filter(|(_, base, _)| {
            bases
                .iter()
                .any(|r| r["productId"] == *base && pc_member(r))
        })
        .map(|(offer, base, expiry)| (offer.into(), (base.into(), expiry)))
        .collect())
}

fn purchase_expiry(
    proof: &LibraryProof,
    source: &str,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    proof
        .purchased_roots
        .get(source)
        .copied()
        .map(|expiry| expiry.min(proof.expiry))
        .filter(|expiry| *expiry > now)
}

#[derive(Debug)]
pub(crate) struct Member {
    pub source: String,
    pub expiry: DateTime<Utc>,
}

fn load_batches(
    ids: &[&str],
    market: &str,
    fetch: &impl Fn(&[&str], &str) -> io::Result<Vec<Value>>,
) -> Vec<Value> {
    ids.chunks(MAX_MEMBERS)
        .flat_map(|batch| fetch(batch, market).unwrap_or_default())
        .collect()
}

// Every route starts at a current purchase, never a public license hint.
// An explicit offer is restricted to that wrapper's actual package plan.
fn membership(
    root: &Value,
    peers: &[Value],
    child: &Value,
    explicit: bool,
    now: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if licenses::forward_matches(root, child)
        && (explicit || refs(child, "bundleParents").any(|x| root["productId"] == x))
    {
        return Some(until);
    }
    if explicit {
        return None;
    }
    std::iter::once(root)
        .chain(peers)
        .filter_map(|via| licenses::member_until(root, via, child, now))
        .max()
        .map(|end| until.min(end))
}

/// For an individual game the candidate bundle is discovered from the exact
/// product. For a bundle preview the already-selected offer is the candidate.
/// In both cases only a matching strict forward edge can yield a member.
pub(crate) fn resolve(
    proof: &LibraryProof,
    ids: &[&str],
    offer: Option<&str>,
    now: DateTime<Utc>,
    fetch: impl Fn(&[&str], &str) -> io::Result<Vec<Value>>,
) -> io::Result<HashMap<String, Member>> {
    if proof.expiry <= now
        || proof.purchased_roots.is_empty()
        || ids.is_empty()
        || ids.len() > MAX_MEMBERS
    {
        return Ok(HashMap::new());
    }
    let targets = fetch(ids, &proof.market)?;
    let parents: BTreeSet<_> = targets
        .iter()
        .filter(|row| pc_member(row))
        .flat_map(|row| {
            offer
                .into_iter()
                .chain(refs(row, "bundleParents").filter(|_| offer.is_none()))
                .chain(licenses::sources(row, now).filter(|_| offer.is_none()))
        })
        .filter(|id| purchase_expiry(proof, id, now).is_some())
        .collect();
    if parents.is_empty() {
        return Ok(HashMap::new());
    }
    let sources = load_batches(
        &parents.iter().copied().collect::<Vec<_>>(),
        &proof.market,
        &fetch,
    );
    let peers = if offer.is_none() {
        let wanted: BTreeSet<_> = targets
            .iter()
            .flat_map(|row| licenses::sources(row, now))
            .collect();
        let ids = licenses::peers(&sources.iter().collect::<Vec<_>>(), now);
        load_batches(
            &ids.intersection(&wanted).copied().collect::<Vec<_>>(),
            &proof.market,
            &fetch,
        )
    } else {
        Vec::new()
    };
    let mut result = HashMap::new();
    for row in &targets {
        let Some(id) = row["productId"]
            .as_str()
            .filter(|id| ids.contains(id) && pc_member(row))
        else {
            continue;
        };
        let source = sources
            .iter()
            .filter_map(|parent| {
                let source = parent["productId"]
                    .as_str()
                    .filter(|source| *source != id && parents.contains(source))?;
                let until = purchase_expiry(proof, source, now)?;
                Some((
                    membership(parent, &peers, row, offer.is_some(), now, until)?,
                    source,
                ))
            })
            .max();
        if let Some((expiry, source)) = source {
            result.insert(
                id.to_owned(),
                Member {
                    source: source.into(),
                    expiry,
                },
            );
        }
    }
    Ok(result)
}

#[cfg(test)]
fn add_library_members(
    page: &mut Value,
    proof: &LibraryProof,
    now: DateTime<Utc>,
    fetch: impl Fn(&[&str], &str) -> io::Result<Vec<Value>>,
) {
    library_members(page, proof, now, None, fetch);
}

pub(super) fn library_members(
    page: &mut Value,
    proof: &LibraryProof,
    now: DateTime<Utc>,
    after: Option<(&str, &str)>,
    fetch: impl Fn(&[&str], &str) -> io::Result<Vec<Value>>,
) -> Option<String> {
    if !matches!(page["kind"].as_str(), Some("all" | "owned")) {
        return None;
    }
    let owned_only = page["kind"] == "owned";
    let rows = page["products"].as_array_mut()?;
    let roots: Vec<_> = rows
        .iter()
        .filter(|row| {
            row["ownedBundleRefs"].is_array()
                && row["productId"]
                    .as_str()
                    .is_some_and(|id| purchase_expiry(proof, id, now).is_some())
        })
        .collect();
    let (peer_after, member_after) = after.unwrap_or_default();
    let mut candidates = licenses::peers(&roots, now)
        .into_iter()
        .filter(|id| *id > peer_after);
    let peer_ids: Vec<_> = candidates.by_ref().take(2 * MAX_MEMBERS).collect();
    let next_peers = candidates
        .next()
        .map(|_| format!("{}:", peer_ids.last().unwrap()));
    drop(candidates);
    let peers = load_batches(&peer_ids, &proof.market, &fetch);
    let mut allowed = std::collections::BTreeMap::new();
    for root in roots {
        let source = root["productId"].as_str()?;
        for via in std::iter::once(root)
            .filter(|_| peer_after.is_empty())
            .chain(
                peers
                    .iter()
                    .filter(|peer| licenses::linked(root, peer, now).is_some()),
            )
        {
            for id in refs(via, "ownedBundleRefs").filter(|id| {
                proof.entries.get(*id).is_none_or(|(kind, until)| {
                    *until <= now || (owned_only && *kind == "gamepass")
                }) && *id != source
                    && *id > member_after
            }) {
                allowed
                    .entry(id)
                    .or_insert_with(std::collections::BTreeMap::new)
                    .insert(source, root);
            }
        }
    }
    // Keep individual requests and the IPC response bounded. Resume by ID,
    // not by count: expired sources can disappear between page reads.
    let ids: Vec<_> = allowed.keys().copied().take(2 * MAX_MEMBERS).collect();
    let next = (allowed.len() > ids.len())
        .then(|| format!("{peer_after}:{}", ids.last().unwrap()))
        .or(next_peers);
    let mut members = Vec::new();
    for batch in ids.chunks(MAX_MEMBERS) {
        let Ok(entries) = fetch(batch, &proof.market) else {
            continue;
        };
        for mut row in entries {
            let Some(id) = row["productId"]
                .as_str()
                .filter(|id| batch.contains(id) && pc_member(&row))
            else {
                continue;
            };
            let sources: Vec<_> = allowed[id]
                .iter()
                .filter_map(|(&source, root)| {
                    let until = purchase_expiry(proof, source, now)?;
                    // A cached public edge must remain valid for the source's
                    // whole remaining display lifetime; install rechecks afresh.
                    (membership(root, &peers, &row, false, now, until)? == until).then_some(source)
                })
                .collect();
            if sources.is_empty() {
                continue;
            }
            row["libraryBundleSources"] = json!(sources);
            row["access"] = "bundle".into();
            members.push(row);
        }
    }
    if after.is_some() {
        rows.clear();
    }
    rows.extend(members);
    next
}

#[cfg(test)]
mod tests {
    use super::*;
    const ROOT: &str = "9PLCPC32SWLZ";
    const FIRST: &str = "9NQ387M27TMV";
    const SECOND: &str = "9NM5W1TDNQZ3";
    const OTHER: &str = "9P60KL3MHCNH";
    fn catalog() -> Value {
        serde_json::from_str(include_str!("core_owned_bundles_fixture.json")).unwrap()
    }
    // PL DisplayCatalog, 2026-12-29. Only the two relevant full-SKU
    // license alternatives retained; the account below is synthetic.
    fn saga() -> Value {
        serde_json::from_str(include_str!("core_bundle_saga_fixture.json")).unwrap()
    }
    const XBOX: &str = "9N9Z4S1RD397";
    const ENHANCED: &str = "9PBW29W139S4";
    const PC: [&str; 4] = [FIRST, SECOND, OTHER, ENHANCED];
    fn saga_proof(root: &str, now: DateTime<Utc>) -> LibraryProof {
        let mut p = proof(now);
        p.entries = [(root.to_string(), ("owned", p.expiry))].into();
        p.purchased_roots = [(root.to_string(), p.expiry)].into();
        p
    }

    #[test]
    fn saga_both_purchased_roots_resolve_four_pc_choices_without_granting_direct_access() {
        let now = "2026-12-29T12:00:00Z".parse().unwrap();
        let data = saga();
        for root in [ROOT, XBOX] {
            let p = saga_proof(root, now);
            let fetch = |ids: &[&str], market: &str| {
                super::super::normalize_products(&data, ids, true, Some(market))
            };
            let mut page = json!({"kind":"owned","products":fetch(&[root],"PL").unwrap(),"accessByProductId":{(root):"owned"}});
            add_library_members(&mut page, &p, now, fetch);
            let shown: BTreeSet<_> = page["products"]
                .as_array()
                .unwrap()
                .iter()
                .skip(1)
                .map(|row| {
                    assert_eq!(row["access"], "bundle");
                    assert_eq!(row["libraryBundleSources"], json!([root]));
                    row["productId"].as_str().unwrap()
                })
                .collect();
            assert_eq!(shown, PC.into(), "Library root {root}");
            assert_eq!(page["accessByProductId"], json!({(root):"owned"}));
            let store = resolve(&p, &PC, None, now, fetch).unwrap();
            for id in PC {
                assert_eq!(store[id].source, root);
                assert!(!p.entries.contains_key(id));
            }
            assert!(resolve(
                &p,
                &["BPPTRQZRJ341", "C03J6WR23XQ9", "C1TBTQBVJMFL"],
                None,
                now,
                fetch
            )
            .unwrap()
            .is_empty());
            assert_eq!(
                resolve(&p, &PC, Some(root), now, fetch).unwrap().len(),
                if root == ROOT { 4 } else { 0 }
            );
        }
    }

    #[test]
    fn late_partner_is_not_starved_by_lower_ids_or_multiple_skus() {
        let now = "2026-12-29T12:00:00Z".parse().unwrap();
        let p = saga_proof(XBOX, now);
        let mut data = saga();
        let keys = data["Products"][0]["DisplaySkuAvailabilities"][0]["Availabilities"][0]
            ["LicensingData"]["SatisfyingEntitlementKeys"]
            .as_array_mut()
            .unwrap();
        for i in 0..48 {
            keys.push(json!({"EntitlementKeys":[format!("big:000{i:09}:0010")]}));
        }
        let fetch = |ids: &[&str], market: &str| {
            assert!(ids.len() <= 24);
            super::super::normalize_products(&data, ids, true, Some(market))
        };
        let page = || json!({"kind":"owned","products":fetch(&[XBOX],"PL").unwrap()});
        let mut first = page();
        let next = library_members(&mut first, &p, now, None, fetch).unwrap();
        assert_eq!(next, "000000000047:");
        assert_eq!(first["products"].as_array().unwrap().len(), 1);
        let mut second = page();
        assert!(library_members(&mut second, &p, now, next.split_once(':'), fetch).is_none());
        assert_eq!(second["products"].as_array().unwrap().len(), 4);
        assert_eq!(resolve(&p, &PC, None, now, fetch).unwrap().len(), 4);
    }

    #[test]
    fn explicit_child_sku_restricts_reverse_and_explicit_offer_paths() {
        let now = "2026-12-29T12:00:00Z".parse().unwrap();
        let p = saga_proof(ROOT, now);
        for sku in ["0010", "0011"] {
            let mut data = saga();
            let edge = &mut data["Products"][1]["DisplaySkuAvailabilities"][0]["Sku"]["Properties"]
                ["BundledSkus"][3];
            assert_eq!(edge["BigId"], FIRST);
            edge["SkuId"] = json!(sku);
            let fetch = |ids: &[&str], market: &str| {
                super::super::normalize_products(&data, ids, true, Some(market))
            };
            for offer in [None, Some(ROOT)] {
                assert_eq!(
                    resolve(&p, &[FIRST], offer, now, fetch)
                        .unwrap()
                        .contains_key(FIRST),
                    sku == "0010"
                );
            }
        }
    }

    #[test]
    fn owned_member_and_direct_subscription_do_not_hide_each_other() {
        let now = Utc::now();
        let mut p = proof(now);
        let data = catalog();
        let fetch = |ids: &[&str], market: &str| {
            super::super::normalize_products(&data, ids, true, Some(market))
        };
        p.entries.insert(FIRST.to_owned(), ("gamepass", p.expiry));
        p.entries.insert(SECOND.to_owned(), ("owned", p.expiry));
        for kind in ["all", "owned"] {
            let mut page = json!({"kind":kind,"products":fetch(&[ROOT],"PL").unwrap()});
            add_library_members(&mut page, &p, now, fetch);
            let rows = page["products"].as_array().unwrap();
            assert_eq!(
                rows.iter()
                    .any(|r| r["productId"] == FIRST && r["access"] == "bundle"),
                kind == "owned"
            );
            assert!(!rows.iter().any(|r| r["productId"] == SECOND));
        }
        assert_eq!(p.entries[FIRST].0, "gamepass");
    }

    #[test]
    fn saga_cross_listing_requires_every_active_market_sku_edge_and_real_purchase() {
        let now = "2026-12-29T12:00:00Z".parse().unwrap();
        let mut p = saga_proof(XBOX, now);
        let check = |data: &Value, p: &LibraryProof| {
            resolve(p, &[OTHER], None, now, |ids, market| {
                super::super::normalize_products(data, ids, true, Some(market))
            })
            .unwrap()
            .remove(OTHER)
        };
        let mut data = saga();
        assert!(check(&data, &p).is_some());
        p.purchased_roots.clear();
        assert!(check(&data, &p).is_none());
        p = saga_proof(XBOX, now);
        p.market = "CZ".into();
        assert!(check(&data, &p).is_none());
        p.market = "PL".into();
        let edge = "/Products/2/DisplaySkuAvailabilities/0/Availabilities/1";
        for (path, value) in [
            (
                "/Products/0/DisplaySkuAvailabilities/0/Availabilities",
                json!([]),
            ),
            (
                "/Products/1/DisplaySkuAvailabilities/0/Availabilities",
                json!([]),
            ),
            (
                "/Products/1/DisplaySkuAvailabilities/0/Sku/Properties/BundledSkus/0/BigId",
                json!(FIRST),
            ),
            (
                "/Products/0/DisplaySkuAvailabilities/0/Sku/SkuId",
                json!("0020"),
            ),
            (
                "/Products/2/DisplaySkuAvailabilities/0/Sku/Properties/IsTrial",
                json!(true),
            ),
            (
                "/Products/2/DisplaySkuAvailabilities/1/Sku/Properties/IsTrial",
                json!(false),
            ),
            (
                "/Products/2/DisplaySkuAvailabilities/0/Sku/Properties/Packages",
                json!([]),
            ),
        ] {
            let mut altered = data.clone();
            *altered.pointer_mut(path).unwrap() = value;
            assert!(check(&altered, &p).is_none(), "{path}");
        }
        for (path, value) in [
            ("/SkuId", json!("0011")),
            ("/Markets", json!(["US"])),
            ("/Actions", json!(["Browse"])),
            (
                "/Conditions/ClientConditions/AllowedPlatforms/0/PlatformName",
                json!("Windows.Xbox"),
            ),
            ("/Conditions/StartDate", json!("2027-01-01T00:00:00Z")),
            ("/Conditions/EndDate", json!(now.to_rfc3339())),
            (
                "/LicensingData/SatisfyingEntitlementKeys/0/EntitlementKeys",
                json!(["big:9N9Z4S1RD397:0010", "big:AAA000000001:0001"]),
            ),
        ] {
            let mut altered = data.clone();
            *altered.pointer_mut(&format!("{edge}{path}")).unwrap() = value;
            assert!(check(&altered, &p).is_none(), "{path}");
        }
        let until = now + chrono::Duration::seconds(2);
        data.pointer_mut(edge).unwrap()["Conditions"]["EndDate"] = json!(until.to_rfc3339());
        assert_eq!(check(&data, &p).unwrap().expiry, until);
        data["Products"][1]["DisplaySkuAvailabilities"][0]["Sku"]["Properties"]["BundledSkus"][0]
            ["SkuId"] = json!("0011");
        assert!(check(&data, &p).is_none());
    }
    fn proof(now: DateTime<Utc>) -> LibraryProof {
        let expiry = now + chrono::Duration::seconds(30);
        LibraryProof {
            account: "fixture".into(),
            market: "PL".into(),
            checked_at: now.to_rfc3339(),
            expiry,
            entries: [(ROOT.into(), ("owned", expiry))].into(),
            purchased_roots: [(ROOT.into(), expiry)].into(),
        }
    }
    #[test]
    fn flight_sim_base_route_never_grants_the_edition_or_addons() {
        const EDITION: &str = "9P2VGCTBMM52";
        const BASE: &str = "9P38D19T7LRV";
        const PREMIUM: &str = "9N7J4DKK7V15";
        let now = Utc::now();
        let mut rights = proof(now);
        rights.market = "DE".into();
        let until = now + chrono::Duration::seconds(10);
        let wrapper = |id: &str, members: &[&str]| {
            json!({"ProductId":id,"ProductType":"Game","Properties":{},"LocalizedProperties":[{"ProductTitle":format!("Edition {id}")}],
            "MarketProperties":[{"Markets":["DE"]}],"DisplaySkuAvailabilities":[{"Sku":{"SkuType":"full","Properties":{"Packages":[],
                "BundledSkus":members.iter().map(|id|json!({"BigId":id})).collect::<Vec<_>>()}}}]})
        };
        let pc = json!({"ProductId":BASE,"ProductType":"Game","LocalizedProperties":[{"ProductTitle":"Microsoft Flight Simulator 2024"}],"Properties":{},"MarketProperties":[{"Markets":["DE"]}],
            "DisplaySkuAvailabilities":[{"Sku":{"SkuType":"full","Properties":{"Packages":[{"PackageFormat":"MSIXVC","ContentId":"12345678-1234-abcd-9876-123456789abc","Architectures":["x64"],"PlatformDependencies":[{"PlatformName":"Windows.Desktop"}]}]}}}]});
        let mut data =
            json!({"Products":[wrapper(EDITION,&[BASE]),wrapper(PREMIUM,&[BASE,OTHER]),pc]});
        let resolve = |data: &Value, rights: &LibraryProof, time| {
            subscription_base_routes(rights, &[EDITION, PREMIUM], time, |ids, region| {
                super::super::normalize_products(data, ids, true, Some(region))
            })
            .unwrap()
        };
        assert!(resolve(&data, &rights, now).is_empty());
        rights.entries.insert(BASE.into(), ("gamepass", until));
        let route = resolve(&data, &rights, now);
        assert_eq!(route.len(), 1);
        assert_eq!(route[EDITION], (BASE.into(), until));
        assert!(!rights.entries.contains_key(EDITION));
        assert!(!route.contains_key(PREMIUM));
        assert!(resolve(&data, &rights, until).is_empty());
        rights.market = "CZ".into();
        assert!(resolve(&data, &rights, now).is_empty());
        rights.market = "DE".into();
        let extra_sku = wrapper(EDITION, &[BASE, OTHER])["DisplaySkuAvailabilities"][0].clone();
        data["Products"][0]["DisplaySkuAvailabilities"]
            .as_array_mut()
            .unwrap()
            .push(extra_sku);
        assert!(
            resolve(&data, &rights, now).is_empty(),
            "intersection of multiple SKUs must not masquerade as a single-base offer"
        );
    }

    #[test]
    fn library_member_batches_preserve_later_games_after_a_failed_batch() {
        let now = Utc::now();
        let proof = proof(now);
        let ids: Vec<_> = (0..47).map(|i| format!("AAA{i:09}")).collect();
        let mut page =
            json!({"kind":"owned","products":[{"productId":ROOT,"ownedBundleRefs":ids}]});
        let sizes = std::cell::RefCell::new(Vec::new());
        add_library_members(&mut page, &proof, now, |batch, _| {
            sizes.borrow_mut().push(batch.len());
            if batch[0] == ids[0] {
                return Err(io::Error::other("offline"));
            }
            Ok(batch
                .iter()
                .map(|id| {
                    json!({"productId":id,"productType":"Game","packageFormat":"MSIXVC",
                "installability":"supported","bundleParents":[ROOT]})
                })
                .collect())
        });
        assert_eq!(sizes.into_inner(), [24, 23]);
        assert_eq!(page["products"][23]["productId"], ids[46]);
        assert_eq!(page["products"][23]["access"], "bundle");
    }

    #[test]
    fn metro_bundle_members_are_separate_pc_choices_not_direct_ownership() {
        let now = Utc::now();
        let data = catalog();
        let proof = proof(now);
        let fetch = |ids: &[&str], market: &str| {
            super::super::normalize_products(&data, ids, true, Some(market))
        };
        let resolved = resolve(&proof, &[FIRST, SECOND, OTHER], None, now, fetch).unwrap();
        assert_eq!(
            resolved.len(),
            2,
            "Only the actual reverse + forward pair is usable from an individual card"
        );
        for id in [FIRST, SECOND] {
            assert_eq!(resolved[id].source, ROOT);
            assert!(!proof.entries.contains_key(id));
        }
        let only = resolve(&proof, &[OTHER], Some(ROOT), now, fetch).unwrap();
        assert_eq!(
            only[OTHER].source, ROOT,
            "the explicit owned parent needs no reverse hint"
        );
        let mut page = json!({"kind":"owned","products":fetch(&[ROOT],"PL").unwrap(),"accessByProductId":{(ROOT):"owned"}});
        add_library_members(&mut page, &proof, now, fetch);
        for id in [FIRST, SECOND] {
            let card = page["products"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["productId"] == id)
                .unwrap();
            assert_eq!(card["access"], "bundle");
            assert_eq!(card["installability"], "supported");
            assert!(page["accessByProductId"].get(id).is_none());
        }
    }
    #[test]
    fn metro_bundle_admission_rejects_wrong_market_unowned_expired_and_conflicting_skus() {
        let now = Utc::now();
        let mut proof = proof(now);
        let original = catalog();
        let mut data = original.clone();
        let member = |data: &Value, proof: &LibraryProof, offer, clock| {
            resolve(proof, &[FIRST], offer, clock, |ids, market| {
                super::super::normalize_products(data, ids, true, Some(market))
            })
            .unwrap()
            .contains_key(FIRST)
        };
        assert!(member(&data, &proof, None, now));
        assert!(!member(&data, &proof, Some(OTHER), now));
        assert!(!member(&data, &proof, None, proof.expiry));
        proof.market = "US".into();
        assert!(!member(&data, &proof, None, now));
        proof.market = "PL".into();
        let source = proof.purchased_roots.remove(ROOT).unwrap();
        assert!(!member(&data, &proof, None, now));
        proof.purchased_roots.insert(ROOT.into(), source);
        let root = data["Products"]
            .as_array()
            .unwrap()
            .iter()
            .position(|p| p["ProductId"] == ROOT)
            .unwrap();
        let mut sku = data["Products"][root]["DisplaySkuAvailabilities"][0].clone();
        let refs = sku["Sku"]["Properties"]["BundledSkus"]
            .as_array_mut()
            .unwrap();
        refs.retain(|r| r["BigId"] != FIRST);
        data["Products"][root]["DisplaySkuAvailabilities"]
            .as_array_mut()
            .unwrap()
            .push(sku);
        assert!(
            !member(&data, &proof, None, now),
            "reverse hint cannot authorize a product absent from another full SKU"
        );
        data = original;
        let child = data["Products"]
            .as_array()
            .unwrap()
            .iter()
            .position(|p| p["ProductId"] == FIRST)
            .unwrap();
        for entry in data["Products"][child]["DisplaySkuAvailabilities"]
            .as_array_mut()
            .unwrap()
        {
            let packages = entry["Sku"]["Properties"]["Packages"]
                .as_array_mut()
                .unwrap();
            packages.retain(|p| p["PackageFormat"] != "MSIXVC");
        }
        assert!(!member(&data, &proof, None, now));
        assert!(!member(&data, &proof, Some(ROOT), now));
    }
}

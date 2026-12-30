//! Local projection only. Never fetch metadata or treat a catalog badge as proof.
use super::*;
use std::collections::HashSet;

fn title_id(row: &Json, key: &str) -> Option<u32> {
    row.text(key)?.parse().ok().filter(|id| *id != 0)
}

fn ids(row: &Json) -> impl Iterator<Item = &str> {
    ["productId", "installProductId"]
        .into_iter()
        .filter_map(|k| row.text(k))
        .filter(|s| !s.is_empty())
}

fn genres(row: &Json) -> impl Iterator<Item = &str> {
    row.items("categories")
        .iter()
        .filter_map(Json::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[derive(Default)]
struct Taste<'a> {
    genres: HashMap<&'a str, u32>,
    publishers: HashSet<&'a str>,
    played: HashSet<u32>,
    products: HashSet<&'a str>,
}

impl Controller {
    // Both projection and texture rebinding must see the same bounded sources.
    pub(super) fn pick_sources(&self, market: Option<&str>) -> (&[Json], &[Json]) {
        let current = |page: &&Json| market.is_some() && page.text("market") == market;
        let more = self
            .store
            .browse
            .as_ref()
            .filter(current)
            .map(|p| p.items("products"))
            .unwrap_or_default();
        let pass = self
            .gamepass
            .shelf
            .as_ref()
            .filter(current)
            .map(|p| p.items("products"))
            .unwrap_or_default();
        (&more[..more.len().min(60)], &pass[..pass.len().min(80)])
    }

    fn pick_taste<'a>(&'a self, market: &str, chart: &'a [Json]) -> Taste<'a> {
        let mut taste = Taste::default();
        let Some((owner, history)) = self.home_history.as_ref() else {
            return taste;
        };
        let auth = AuthVm::from_json(&self.snapshot);
        if auth.stored != Some(true)
            || auth.username.as_ref().is_none_or(|s| s.trim().is_empty())
            || Self::home_history_owner(&self.snapshot).as_ref() != Some(owner)
        {
            return taste;
        }
        // Unlike the combined Recently Played shelf, installation timestamps and names
        // are not evidence of this player's preferences.
        let now = chrono::Utc::now();
        let mut recent = history
            .items("")
            .iter()
            .take(100)
            .filter_map(|row| {
                let date = chrono::DateTime::parse_from_rfc3339(row.text("lastPlayed")?).ok()?;
                let age = now.signed_duration_since(date);
                (age >= chrono::Duration::zero() && age <= chrono::Duration::days(180))
                    .then_some((age, title_id(row, "titleId")?))
            })
            .collect::<Vec<_>>();
        recent.sort_unstable();
        let configured = SettingsVm::from_json(&self.snapshot).market;
        let library = self
            .library
            .page
            .as_deref()
            .filter(|_| self.library_page_current());
        let metadata = chart.iter().chain(
            [self.gamepass.shelf.as_ref(), library]
                .into_iter()
                .flatten()
                .filter(|page| page.text("market").is_none_or(|m| m == market))
                .flat_map(|page| page.items("products")),
        );
        for (age, title) in recent {
            if taste.played.len() >= 12 {
                break;
            }
            if !taste.played.insert(title) {
                continue;
            }
            let mapped = self
                .recent_art
                .iter()
                .find(|art| art.title_id == title && art.market == configured)
                .and_then(|art| art.product_id.as_deref());
            taste.products.extend(mapped);
            let Some(source) = metadata.clone().find(|p| {
                let exact = match title_id(p, "xboxTitleId") {
                    Some(id) => id == title,
                    None => mapped.is_some_and(|id| ids(p).any(|s| s == id)),
                };
                exact && genres(p).next().is_some()
            }) else {
                continue;
            };
            taste.products.extend(ids(source));
            // Only fresh, complete catalog activity; local installation IDs are
            // not product IDs. Missing minutes have no negative weight.
            let long_play = self.activity_cache.iter().any(|(key, at, data)| {
                key.owner == *owner
                    && key.market == market
                    && key.installed.is_none()
                    && ids(source).any(|id| id == key.target)
                    && at.elapsed().as_secs() < 120
                    && data.text("status") == Some("available")
                    && data.flag("partial") == Some(false)
                    && data
                        .number("minutesPlayed")
                        .is_some_and(|n| (120.0..=1_000_000_000.0).contains(&n))
            });
            let weight = match age.num_days() {
                0..=14 => 6,
                15..=60 => 4,
                _ => 2,
            } + u32::from(long_play);
            for genre in genres(source) {
                *taste.genres.entry(genre).or_default() += weight;
            }
            if let Some(publisher) = source.text("publisher").filter(|s| !s.trim().is_empty()) {
                taste.publishers.insert(publisher);
            }
        }
        taste
    }

    // Keep a stable order across resizes. Twelve covers a wide desktop page
    // plus a few cards for scrolling. Never fetch pages to reach this target.
    pub(crate) fn home_picks(&self) -> (usize, Vec<Json>) {
        const PAGE: usize = 12;
        let Some(feed) = &self.store.featured else {
            return (0, vec![]);
        };
        let market = self.ui_catalog_market();
        if feed
            .text("market")
            .is_some_and(|m| Some(m) != market.as_deref())
        {
            return (0, vec![]);
        }
        let chart = feed.items("products");
        let taste = market
            .as_deref()
            .map(|m| self.pick_taste(m, chart))
            .unwrap_or_default();
        let local = self.local_games();
        let mut excluded = local
            .games
            .iter()
            .flat_map(|g| [g.store_id.as_deref(), g.offer_product_id.as_deref()])
            .flatten()
            .map(str::to_ascii_uppercase)
            .collect::<HashSet<_>>();
        excluded.extend(taste.products.iter().map(|id| id.to_ascii_uppercase()));
        let mut titles = taste.played;
        // Reuse already known installation identities without opening manifests on paint.
        let known = self.installed_title_ids.borrow();
        for game in &local.games {
            if let Some((path, version, Some(title))) = known.get(&game.id) {
                if path == &game.path && version == &game.installed_version {
                    titles.insert(*title);
                }
            }
        }
        let (more, pass) = self.pick_sources(market.as_deref());
        let pass = if taste.genres.is_empty() {
            &[][..]
        } else {
            pass
        };
        // Only already loaded TopPaid pages and related games from the editorial
        // collection. Never mine search results or list unrelated Game Pass cards.
        let pool = chart
            .iter()
            .map(|p| (p, false, false))
            .chain(more.iter().map(|p| (p, true, false)))
            .chain(pass.iter().map(|p| (p, true, true)));
        let mut groups = HashSet::new();
        for (row, _, _) in pool.clone() {
            if row.text("installability") == Some("unsupported")
                || row.bool_or("skipChartPreview", false)
            {
                excluded.extend(row.text("productId").map(str::to_ascii_uppercase));
                continue;
            }
            let title = title_id(row, "xboxTitleId");
            if title.is_some_and(|id| titles.contains(&id))
                || ids(row).any(|s| excluded.contains(&s.to_ascii_uppercase()))
            {
                titles.extend(title);
                excluded.extend(ids(row).map(str::to_ascii_uppercase));
            }
        }
        let mut related = vec![];
        let mut ranked = vec![];
        // Featured already filters DLC and groups editions. Also collapse visible
        // aliases and exclude known unsupported games in the disk preview.
        for (p, extra, editorial) in pool {
            let Some(id) = p.text("productId").filter(|s| !s.is_empty()) else {
                continue;
            };
            let title = title_id(p, "xboxTitleId");
            if p.text("installability") == Some("unsupported")
                || p.bool_or("skipChartPreview", false)
                || p.text("productType").is_some_and(|kind| kind != "Game")
                || ids(p).any(|s| excluded.contains(&s.to_ascii_uppercase()))
                || title.is_some_and(|t| titles.contains(&t))
                || p.text("productGroupId")
                    .filter(|g| !g.is_empty())
                    .is_some_and(|group| !groups.insert(group))
            {
                continue;
            }
            excluded.extend(ids(p).map(str::to_ascii_uppercase));
            titles.extend(title);
            let affinity: u32 = genres(p).filter_map(|g| taste.genres.get(g)).sum();
            let publisher = p
                .text("publisher")
                .is_some_and(|s| taste.publishers.contains(s));
            let pass = self.product_access(id).as_deref() == Some("gamepass");
            let score = if affinity == 0 {
                0
            } else {
                affinity * 4 + u32::from(publisher) * 2 + u32::from(pass)
            };
            if score > 0 {
                related.push((extra, std::cmp::Reverse(score), p));
            } else if !editorial {
                ranked.push(p);
            }
        }
        // Preserve the original personalized prefix, then add further genre
        // matches. Only fill a short page with explicitly labelled chart games.
        related.sort_by_key(|&(extra, score, _)| (extra, score));
        let count = related.len().min(40);
        let limit = if count == 0 { 40 } else { PAGE.max(count) };
        let rows = related
            .into_iter()
            .map(|(_, _, p)| p)
            .chain(ranked)
            .take(limit)
            .cloned()
            .collect();
        (count, rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Controller {
        let mut c = Controller::new(Lang::new("en"));
        c.snapshot = Json::from_value(
            &json!({"auth":{"stored":true,"player":"A","username":"Store"},"settings":{"market":"CZ"}}),
        );
        c.store.featured = Some(Json::from_value(&json!({"market":"CZ","products":[
            {"productId":"AAA000000001","categories":["Race"]},
            {"productId":"AAA000000002","categories":["Sim"],"includedWith":"Game Pass"},
            {"productId":"AAA000000003","categories":["Race"],"publisher":"Studio"},
            {"productId":"AAA000000004","categories":["Sim"]},
            {"productId":"AAA000000005","publisher":"Studio"}
        ]})));
        c.gamepass.shelf = Some(Json::from_value(&json!({"market":"CZ","products":[
            {"productId":"BBB000000001","xboxTitleId":"1","categories":["Race"],"publisher":"Studio"},
            {"productId":"BBB000000002","xboxTitleId":"2","categories":["Sim"]}
        ]})));
        c
    }

    fn played(c: &mut Controller, titles: &[u32]) {
        let rows=titles.iter().map(|title|json!({"titleId":title.to_string(),"name":"Same", "lastPlayed":chrono::Utc::now().to_rfc3339()})).collect::<Vec<_>>();
        c.home_history = Some((
            Controller::home_history_owner(&c.snapshot).unwrap(),
            Json::from_value(&json!(rows)),
        ));
    }
    fn ids_of(c: &Controller) -> Vec<String> {
        c.home_picks()
            .1
            .iter()
            .map(|r| r.string("productId"))
            .collect()
    }

    #[test]
    fn same_catalog_changes_only_for_current_store_player_and_matching_genres() {
        let mut c = setup();
        let original = c.store.featured.clone();
        assert_eq!(c.home_picks().0, 0);
        played(&mut c, &[1]);
        assert_eq!(c.home_picks().0, 2);
        assert_eq!(
            ids_of(&c),
            [
                "AAA000000003",
                "AAA000000001",
                "AAA000000002",
                "AAA000000004",
                "AAA000000005"
            ]
        );
        for auth in [
            json!({"stored":true,"player":"B","username":"Store"}),
            json!({"stored":true,"player":"A","username":"Other"}),
            json!({"stored":false,"player":"A","username":"Store"}),
            json!({"stored":true,"running":true,"player":"A","username":"Store"}),
        ] {
            c.snapshot.set("auth", Some(Json::from_value(&auth)));
            assert_eq!(c.home_picks().0, 0);
        }
        c.snapshot.set(
            "auth",
            Some(Json::from_value(
                &json!({"stored":true,"player":"B","username":"Store"}),
            )),
        );
        played(&mut c, &[2]);
        assert_eq!(c.home_picks().0, 2);
        assert_eq!(
            ids_of(&c),
            [
                "AAA000000002",
                "AAA000000004",
                "AAA000000001",
                "AAA000000003",
                "AAA000000005"
            ]
        );
        played(&mut c, &[99]);
        assert_eq!(c.home_picks().0, 0);
        c.recent_art.push(RecentArtwork {
            title_id: 99,
            market: "US".into(),
            product_id: Some("AAA000000001".into()),
            attempts: 1,
            retry_at: None,
            hero: None,
            request: None,
        });
        assert_eq!(c.home_picks().0, 0);
        c.recent_art[0].market = "CZ".into();
        assert_eq!(c.home_picks().0, 2);
        assert_eq!(
            ids_of(&c),
            [
                "AAA000000003",
                "BBB000000001",
                "AAA000000002",
                "AAA000000004",
                "AAA000000005"
            ]
        );
        c.snapshot
            .set("settings", Some(Json::from_value(&json!({"market":"US"}))));
        assert!(ids_of(&c).is_empty());
        assert_eq!(c.store.featured, original);
    }

    #[test]
    fn recent_genres_beat_older_matches_and_only_current_library_supplies_them() {
        let mut c = setup();
        c.snapshot.set(
            "credentialStore",
            Some(Json::from_value(&json!({"provider":"portable"}))),
        );
        c.implemented.push("account-library".into());
        c.library.page = c.gamepass.shelf.take().map(std::rc::Rc::new);
        let now = chrono::Utc::now();
        let row = |id: &str, days: i64| json!({"titleId":id,"lastPlayed":(now-chrono::Duration::days(days)).to_rfc3339()});
        c.home_history = Some((
            Controller::home_history_owner(&c.snapshot).unwrap(),
            Json::from_value(&json!([
                row("1",42),row("1",45),row("2",1),row("1",-1),{"titleId":"1","lastPlayed":"bad"}
            ])),
        ));
        assert_eq!(c.home_picks().0, 0);
        c.library.loaded_identity = c.library_identity();
        assert_eq!(c.home_picks().0, 4);
        assert_eq!(
            ids_of(&c),
            [
                "AAA000000002",
                "AAA000000004",
                "AAA000000003",
                "AAA000000001",
                "AAA000000005"
            ]
        );
        c.home_history.as_mut().unwrap().1 =
            Json::from_value(&json!([row("1", 181), row("2", -1)]));
        assert_eq!(c.home_picks().0, 0);
    }

    #[test]
    fn five_matches_expand_before_the_chart_tail_without_cross_market_or_alias_leaks() {
        let mut c = setup();
        c.snapshot.set(
            "games",
            Some(Json::from_value(
                &json!([{"id":"installed","storeId":"BASE"}]),
            )),
        );
        played(&mut c, &[1]);
        c.store.featured = Some(Json::from_value(
            &json!({"market":"CZ","products":(0..20).map(|i|json!({
            "productId":format!("P{i}"),"categories":[if i%4==0 {"Race"} else {"Strategy"}]
        })).collect::<Vec<_>>()}),
        ));
        let original = c.store.featured.clone();
        c.store.browse = Some(Json::from_value(&json!({"market":"CZ","products":[
            {"productId":"Next","categories":["Race"]},
            {"productId":"Ignored","installProductId":"BASE","categories":["Race"]},
            {"productId":"DLC","productType":"Durable","categories":["Race"]},
            {"productId":"Unsupported","installability":"unsupported","categories":["Race"]}
        ]})));
        c.gamepass.shelf = Some(Json::from_value(&json!({"market":"CZ","products":[
            {"productId":"Seed","xboxTitleId":"1","categories":["Race"],"publisher":"Studio"},
            {"productId":"Pass","categories":["Race"],"publisher":"Studio","xboxTitleId":"2"},
            {"productId":"Alias","categories":["Race"],"xboxTitleId":"2"},
            {"productId":"Next","categories":["Race"]},{"productId":"Other","categories":["Strategy"]}
        ]})));
        assert_eq!(c.home_picks().0, 7);
        assert_eq!(
            ids_of(&c),
            ["P0", "P4", "P8", "P12", "P16", "Pass", "Next", "P1", "P2", "P3", "P5", "P6"]
        );
        c.store
            .browse
            .as_mut()
            .unwrap()
            .set("market", Some(Json::Text("US".into())));
        assert_eq!(c.home_picks().0, 7); // Next still comes from the current Game Pass collection.
        c.gamepass
            .shelf
            .as_mut()
            .unwrap()
            .set("market", Some(Json::Text("US".into())));
        assert_eq!(c.home_picks().0, 0);
        assert_eq!(
            ids_of(&c),
            (0..20).map(|i| format!("P{i}")).collect::<Vec<_>>()
        );
        assert_eq!(c.store.featured, original);
    }

    #[test]
    fn extra_matches_are_bounded_and_do_not_displace_the_original_prefix() {
        let mut c = setup();
        played(&mut c, &[1]);
        c.store.browse = Some(Json::from_value(
            &json!({"market":"CZ","products":(0..200).map(|i|json!({
            "productId":format!("Extra{i}"),"categories":["Race"],"publisher":if i==60 {"Studio"}else{"Other"}
        })).collect::<Vec<_>>()}),
        ));
        assert_eq!(c.home_picks().0, 40);
        assert_eq!(ids_of(&c).len(), 40);
        assert_eq!(&ids_of(&c)[..3], ["AAA000000003", "AAA000000001", "Extra0"]);
        assert_eq!(ids_of(&c)[39], "Extra37");
    }

    #[test]
    fn badge_or_expired_pass_is_not_access_and_partial_minutes_do_not_rank() {
        let mut c = setup();
        played(&mut c, &[2]);
        let proof = |expires: i64| {
            Json::from_value(
                &json!({"account":"Store","configuredMarket":"CZ","expiresAtMs":expires,"accessByProductId":{"AAA000000004":"gamepass"}}),
            )
        };
        c.store_access.insert("AAA000000004".into(), proof(chrono::Utc::now().timestamp_millis() + 60000));
        assert_eq!(ids_of(&c)[0], "AAA000000004");
        c.store_access.insert("AAA000000004".into(), proof(1));
        assert_eq!(ids_of(&c)[0], "AAA000000002");
        played(&mut c, &[1, 2]);
        let key = ActivityKey {
            owner: Controller::home_history_owner(&c.snapshot).unwrap(),
            market: "CZ".into(),
            target: "BBB000000002".into(),
            installed: None,
        };
        c.activity_cache.push((
            key,
            std::time::Instant::now(),
            Json::from_value(&json!({"status":"available","partial":true,"minutesPlayed":200})),
        ));
        assert_eq!(ids_of(&c)[0], "AAA000000003");
        c.activity_cache[0]
            .2
            .set("partial", Some(Json::Bool(false)));
        assert_eq!(ids_of(&c)[0], "AAA000000002");
        c.activity_cache[0].0.owner = "former".into();
        assert_eq!(ids_of(&c)[0], "AAA000000003");
    }

    #[test]
    fn fallback_does_not_infer_from_names_local_timestamps_or_missing_categories() {
        let mut c = setup();
        c.snapshot.set("games",Some(Json::from_value(&json!([{"id":"local","title":"Same","lastPlayed":chrono::Utc::now().to_rfc3339(),"storeId":"BASE","offerProductId":"OFFER"}]))));
        c.store.featured = Some(Json::from_value(&json!({"market":"CZ","products":[
            {"productId":"A","installProductId":"base"},{"productId":"OFFER"},
            {"productId":"B","productType":"Durable"},{"productId":"C","skipChartPreview":true},
            {"productId":"D","installability":"unsupported"},
            {"productId":"E","installProductId":"F","title":"Same","xboxTitleId":"77"},
            {"productId":"F"},{"productId":"G","installProductId":"F"},{"productId":"H","xboxTitleId":"77"},
            {"productId":"I","publisher":"Studio","title":"Same"}
        ]})));
        assert_eq!(ids_of(&c), ["E", "I"]);
        played(&mut c, &[1]);
        assert_eq!(c.home_picks().0, 0);
        assert_eq!(ids_of(&c), ["E", "I"]);
        played(&mut c, &[77]);
        assert_eq!(c.home_picks().0, 0);
        assert_eq!(ids_of(&c), ["I"]);
    }
}

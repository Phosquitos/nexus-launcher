use super::*;
use crate::domain::{connection::Connection, json::Fields};
use serde_json::{json, Value};
use slint::Model;

fn save(ui: &crate::generated::App, name: &str) {
    if let Some(dir) = std::env::var_os("NEXUS_LIBRARY_CAPTURE") {
        let shot = ui.window().take_snapshot().unwrap();
        image::RgbaImage::from_raw(shot.width(), shot.height(), shot.as_bytes().to_vec())
            .unwrap()
            .save(std::path::PathBuf::from(dir).join(format!("107-{name}.png")))
            .unwrap();
    }
}

#[test]
fn owned_installed_bundle_member_is_visible_once_after_paging() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(ScenePlatform {
        window: window.clone(), clock: Rc::new(Cell::new(Duration::ZERO)),
    })).unwrap();
    let ui = crate::generated::App::new().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    let (wire, requests) = crate::wire::Wire::capturing_for_tests();
    let mut c = Controller::new(crate::i18n::Lang::new("en"));
    c.page = "library".into();
    c.implemented.push("account-library".into());
    let snapshot = |user: &str| json!({"settings":{"firstRunCompleted":true,"market":"PL"},
        "auth":{"stored":true,"username":user},"credentialStore":{"provider":"portable"},
        "games":[{"id":"pc","title":"Metro","storeId":"9nm5w1tdnqz3","installState":"ready"},
                 {"id":"other","title":"Metro","storeId":"C03J6WR23XQ9","installState":"ready"}]});
    c.apply_snapshot(&ui, &snapshot("A"));
    c.library.kind = "owned".into();
    c.library.play_state = "installed".into();
    c.library_load(&ui, &wire, false);
    let reply = |c: &mut Controller, value: Value| {
        let msg: Value = serde_json::from_slice(&requests.try_recv().unwrap()[4..]).unwrap();
        assert_eq!(msg["method"], "account-library");
        let id = msg["id"].as_str().unwrap();
        wire.complete_request(id);
        c.response(&ui, &wire, id, true, &value, None);
    };
    let count = || ui.get_library_rows().iter().map(|row|row.cards.row_count()).sum::<usize>();
    reply(&mut c, json!({"cursor":"more","kind":"owned","checkedAt":"now","products":[],
        "accessByProductId":{"9PLCPC32SWLZ":"owned"}}));
    assert_eq!(count(), 0);
    assert!(c.library_searching());
    c.advance_library_search(&ui, &wire);
    reply(&mut c, json!({"accessCursor":"more","kind":"owned","checkedAt":"now",
        "products":[{"productId":"9NM5W1TDNQZ3","title":"Metro","access":"bundle",
                     "libraryBundleSources":["9PLCPC32SWLZ"],"installability":"supported"}]}));
    assert_eq!(count(), 1);
    assert!(!c.library_searching());
    c.intent(&ui, &wire, "fixture", &Connection::Ready, "library-play", "", "all");
    assert_eq!(count(), 1);
    assert!(c.library.page.as_ref().unwrap().child("accessByProductId").unwrap().text("9NM5W1TDNQZ3").is_none());
    c.apply_snapshot(&ui, &snapshot("B"));
    assert_eq!(count(), 0);
}

#[test]
fn coalesce_library_reads_and_discard_superseded_access() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(ScenePlatform {
        window: window.clone(),
        clock,
    }))
    .unwrap();
    let ui = crate::generated::App::new().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    let (wire, requests) = crate::wire::Wire::capturing_for_tests();
    let mut c = Controller::new(crate::i18n::Lang::new("en"));
    c.page = "library".into();
    c.implemented.push("account-library".into());
    let snapshot = |user: &str| json!({"settings":{"firstRunCompleted":true,"market":"CZ"},"auth":{"stored":true,"username":user},"credentialStore":{"provider":"portable"}});
    c.apply_snapshot(&ui, &snapshot("A"));
    let take = |kind: &str, cursor: Value| {
        let msg: Value = serde_json::from_slice(&requests.try_recv().unwrap()[4..]).unwrap();
        assert_eq!(msg["method"], "account-library");
        assert_eq!(msg["args"], json!([kind, cursor, false, null]));
        msg["id"].as_str().unwrap().to_owned()
    };
    let reply = |c: &mut Controller, id: &str, result: Value, error: Option<Value>| {
        wire.complete_request(id);
        c.response(&ui, &wire, id, error.is_none(), &result, error.as_ref());
    };
    c.library_load(&ui, &wire, false);
    let first = take("all", Value::Null);
    reply(
        &mut c,
        &first,
        json!({"cursor":"old","products":[],"accessByProductId":{"9AAAAAAAAAAA":"owned"}}),
        None,
    );
    c.library_load(&ui, &wire, false);
    let delayed = take("all", json!("old"));
    for value in ["owned", "gamepass", "all", "owned"] {
        c.intent(
            &ui,
            &wire,
            "fixture",
            &Connection::Ready,
            "library-access",
            "",
            value,
        );
        assert!(requests.try_recv().is_err() && c.library.loading && c.library.page.is_none());
    }
    reply(
        &mut c,
        &delayed,
        json!({"accessCursor":"old","products":[{"productId":"9AAAAAAAAAAA"}]}),
        None,
    );
    let owned = take("owned", Value::Null);
    assert!(c.library.page.is_none() && c.library.error.is_none());
    c.intent(
        &ui,
        &wire,
        "fixture",
        &Connection::Ready,
        "library-scope",
        "",
        "recent",
    );
    reply(
        &mut c,
        &owned,
        Value::Null,
        Some(json!({"code":"PROFILE_BUSY"})),
    );
    let recent = take("all", Value::Null);
    assert!(c.library.recent && c.library.error.is_none());
    for user in ["B", "A"] {
        c.apply_snapshot(&ui, &snapshot(user));
        c.library_load(&ui, &wire, false);
        assert!(requests.try_recv().is_err() && c.library.page.is_none());
    }
    reply(
        &mut c,
        &recent,
        json!({"products":[],"accessByProductId":{"9AAAAAAAAAAA":"owned"}}),
        None,
    );
    let current = take("all", Value::Null);
    assert!(c.library.page.is_none());
    reply(
        &mut c,
        &current,
        json!({"products":[],"accessByProductId":{"9BBBBBBBBBBB":"gamepass"}}),
        None,
    );
    let access = c
        .library
        .page
        .as_ref()
        .unwrap()
        .child("accessByProductId")
        .unwrap();
    assert_eq!(access.text("9AAAAAAAAAAA"), None);
    assert_eq!(access.text("9BBBBBBBBBBB"), Some("gamepass"));
    c.library_load(&ui, &wire, false);
    let failed = take("all", Value::Null);
    reply(
        &mut c,
        &failed,
        Value::Null,
        Some(json!({"code":"LIBRARY_CHANGED"})),
    );
    assert!(ui.get_library_refresh_enabled() && !ui.get_library_error().is_empty());
    assert!(c.library.page.is_none() && requests.try_recv().is_err());
    save(&ui, "error");
}

#[test]
fn notice_art_batches_exact_targets_and_reuses_library_poster() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(ScenePlatform {
        window: window.clone(),
        clock,
    }))
    .unwrap();
    let ui = crate::generated::App::new().unwrap();
    window.set_size(PhysicalSize::new(1520, 1080));
    ui.show().unwrap();
    let (wire, requests) = crate::wire::Wire::capturing_for_tests();
    let mut c = Controller::new(crate::i18n::Lang::new("en"));
    c.implemented
        .extend([crate::core_catalog::ARTWORK, "check-game-updates"].map(str::to_owned));
    let games=(0..16).map(|i|json!({"id":format!("game-{i}"),"title":format!("Game {i:02}"),"storeId":format!("9P{i:010}"),"installState":"ready"})).collect::<Vec<_>>();
    let updates = (5..16)
        .map(|i| {
            (
                format!("game-{i}"),
                json!({"available":true,"latestVersion":"2.0"}),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    c.apply_snapshot(
        &ui,
        &json!({"settings":{"firstRunCompleted":true},"games":games,"gameUpdates":updates}),
    );
    c.intent(
        &ui,
        &wire,
        "fixture",
        &Connection::Ready,
        "notifications-toggle",
        "",
        "",
    );
    let msg: Value = serde_json::from_slice(&requests.try_recv().unwrap()[4..]).unwrap();
    assert_eq!(msg["method"], crate::core_catalog::ARTWORK);
    let mut products = vec![];
    for id in msg["args"][0].as_array().unwrap() {
        let id = id.as_str().unwrap();
        let i = id[2..].parse::<u8>().unwrap();
        let url = format!("https://store-images.s-microsoft.com/image/poster-{i}");
        let mut raw = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(80 + i as u32, 100);
        raw.make_mut_bytes()
            .chunks_exact_mut(4)
            .for_each(|p| p.copy_from_slice(&[i.wrapping_mul(71), i.wrapping_mul(37), 140, 255]));
        c.images()
            .insert_fixture(format!("nexus-thumb:{url}"), slint::Image::from_rgba8(raw));
        products.push(json!({"productId":id,"posterUrl":url,"squareUrl":format!("https://store-images.s-microsoft.com/image/square-{i}")}));
    }
    let id = msg["id"].as_str().unwrap();
    wire.complete_request(id);
    c.response(&ui, &wire, id, true, &json!({"products":products}), None);
    assert_eq!(ui.get_notices().row_count(), 11);
    for n in ui.get_notices().iter() {
        let i = n.target.as_str()[5..].parse::<u32>().unwrap();
        assert!(n.loaded);
        assert_eq!(n.picture.size().width, 80 + i);
    }
    assert!(requests.try_recv().is_err());
    save(&ui, "notices");
}
#[test]
fn busy_library_and_bell_metadata_converge_after_scroll() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(ScenePlatform {
        window: window.clone(),
        clock,
    }))
    .unwrap();
    let ui = crate::generated::App::new().unwrap();
    window.set_size(PhysicalSize::new(1920, 1080));
    ui.show().unwrap();
    let (wire, requests) = crate::wire::Wire::capturing_for_tests();
    let mut c = Controller::new(crate::i18n::Lang::new("en"));
    c.implemented
        .extend([crate::core_catalog::ARTWORK, "check-game-updates"].map(str::to_owned));
    let games=(0..120).map(|i|json!({"id":format!("game-{i}"),"title":format!("Game {i:03}"),"storeId":format!("9P{i:010}"),"installState":"ready"})).collect::<Vec<_>>();
    let updates = (5..29)
        .map(|i| {
            (
                format!("game-{i}"),
                json!({"available":true,"latestVersion":"2.0"}),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    c.page = "library".into();
    c.library_art_rows = (5, 10);
    c.library.compact = false;
    c.apply_snapshot(
        &ui,
        &json!({"settings":{"firstRunCompleted":true},"games":games,"gameUpdates":updates}),
    );
    assert_eq!(ui.get_library_columns(), 6);
    let act = |c: &mut Controller, a: &str, t: &str, v: &str| {
        c.intent(&ui, &wire, "fixture", &Connection::Ready, a, t, v)
    };
    let drain = |c: &mut Controller, missing: Option<usize>| {
        let mut ids = std::collections::HashSet::new();
        let mut batches = 0;
        while let Ok(bytes) = requests.try_recv() {
            batches += 1;
            let msg: Value = serde_json::from_slice(&bytes[4..]).unwrap();
            assert_eq!(msg["method"], crate::core_catalog::ARTWORK);
            let batch = msg["args"][0].as_array().unwrap();
            assert!((1..=24).contains(&batch.len()));
            let mut rows = vec![];
            for id in batch {
                let id = id.as_str().unwrap();
                let i = id[2..].parse::<usize>().unwrap();
                assert!(ids.insert(i), "unexpected repeat of {i} during idle");
                if missing == Some(i) {
                    continue;
                }
                let url = format!("https://store-images.s-microsoft.com/image/poster-{i}");
                c.images().insert_fixture(
                    format!("nexus-thumb:{url}"),
                    slint::Image::from_rgba8(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(
                        80 + i as u32,
                        100,
                    )),
                );
                rows.push(json!({"productId":id,"posterUrl":url}));
            }
            // Hold the response across unrelated paints; only one request can own a batch.
            c.paint(&ui);
            c.poll_artwork(&ui);
            assert!(requests.try_recv().is_err());
            let id = msg["id"].as_str().unwrap();
            wire.complete_request(id);
            c.response(&ui, &wire, id, true, &json!({"products":rows}), None);
            assert!(c.artwork_metadata_count() <= if c.notifications_open { 88 } else { 64 });
        }
        for _ in 0..4 {
            c.poll_artwork(&ui);
            c.advance_installed_art_retry(&ui, &wire);
            c.paint(&ui);
        }
        assert!(requests.try_recv().is_err());
        eprintln!(
            "{batches} batches, {} unique products, {} retained",
            ids.len(),
            c.artwork_metadata_count()
        );
        ids
    };
    let loaded = |first| {
        ui.get_library_rows()
            .iter()
            .skip(first)
            .take(6)
            .map(|r| r.cards.iter().filter(|card| card.loaded).count())
            .sum::<usize>()
    };
    act(&mut c, "notifications-toggle", "", "");
    assert_eq!(drain(&mut c, None).len(), 65);
    assert_eq!(loaded(5), 36);
    assert_eq!(ui.get_notices().iter().filter(|n| n.loaded).count(), 24);
    act(&mut c, "library-art-window", "11", "16");
    assert_eq!(drain(&mut c, Some(72)).len(), 36);
    assert_eq!(loaded(11), 35);
    act(&mut c, "notifications-toggle", "", "");
    assert!(drain(&mut c, None).is_empty());
    assert!(c.artwork_metadata_count() <= 64);
    act(&mut c, "library-art-window", "5", "10");
    drain(&mut c, None);
    assert_eq!(loaded(5), 36);
    act(&mut c, "library-art-window", "11", "16");
    assert!(drain(&mut c, None).contains(&72));
    assert_eq!(loaded(11), 36);
}

#[test]
fn late_history_product_without_hero_uses_public_poster_only() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(ScenePlatform { window, clock })).unwrap();
    let ui = crate::generated::App::new().unwrap();
    let (wire, frames) = crate::wire::Wire::capturing_for_tests();
    let mut c = Controller::new(crate::i18n::Lang::new("en"));
    c.implemented.extend(
        [
            "xbox-social-people",
            "catalog-search",
            crate::core_catalog::ARTWORK,
        ]
        .map(str::to_owned),
    );
    c.apply_snapshot(&ui,&json!({"settings":{"firstRunCompleted":true,"market":"CZ"},"auth":{"stored":true,"username":"fixture-store","player":"fixture-player"},"games":[]}));
    let take = || serde_json::from_slice::<Value>(&frames.try_recv().unwrap()[4..]).unwrap();
    let reply = |c: &mut Controller, request: Value, result: Value| {
        let id = request["id"].as_str().unwrap();
        wire.complete_request(id);
        c.response(&ui, &wire, id, true, &result, None);
    };
    c.initial(&ui, &wire);
    let history = take();
    assert_eq!(history["args"], json!(["games", "me"]));
    reply(
        &mut c,
        history,
        json!({"items":[{"titleId":"42","name":"Game 42","lastPlayed":"2026-11-25T10:00:00Z"}]}),
    );
    let lookup = take();
    assert_eq!(lookup["args"], json!([{"xboxTitleId":"42"}]));
    c.navigate_live(&ui, &wire, "library");
    c.intent(
        &ui,
        &wire,
        "fixture",
        &Connection::Ready,
        "library-scope",
        "",
        "recent",
    );
    assert!(frames.try_recv().is_err());
    reply(
        &mut c,
        lookup,
        json!({"xboxTitleId":"42","productId":"AAA000000001"}),
    );
    let art = take();
    assert_eq!(art["method"], crate::core_catalog::ARTWORK);
    assert_eq!(art["args"], json!([["AAA000000001"]]));
    let url = "https://store-images.s-microsoft.com/image/history-only";
    c.images().insert_fixture(
        format!("nexus-thumb:{url}"),
        slint::Image::from_rgba8(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(20, 30)),
    );
    reply(
        &mut c,
        art,
        json!({"products":[{"productId":"AAA000000001","posterUrl":url}]}),
    );
    let card = ui
        .get_library_rows()
        .row_data(0)
        .unwrap()
        .cards
        .row_data(0)
        .unwrap();
    assert_eq!(card.key, "xbox-recent:42");
    assert!(card.loaded);
    assert!(!card.action_enabled);
    assert!(c.library.page.is_none() && frames.try_recv().is_err());
}

#[test]
fn home_sidebar_omission_gets_one_library_retry_even_after_navigation() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(ScenePlatform { window, clock })).unwrap();
    let ui = crate::generated::App::new().unwrap();
    let (wire, frames) = crate::wire::Wire::capturing_for_tests();
    let mut c = Controller::new(crate::i18n::Lang::new("en"));
    c.implemented.push(crate::core_catalog::ARTWORK.into());
    let a = "9NV8BWGH15GN";
    let b = "9PD5BM2Z8C4L";
    let cover = "https://store-images.s-microsoft.com/image/recovered";
    c.images().insert_fixture(format!("nexus-thumb:{cover}"),
        slint::Image::from_rgba8(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(80, 120)));
    c.apply_snapshot(&ui, &json!({"settings":{"firstRunCompleted":true},"games":[
        {"id":"a","title":"A","storeId":a,"installState":"ready"},
        {"id":"b","title":"B","storeId":b,"installState":"ready"}
    ]}));
    let answer = |c: &mut Controller, rows: Value| {
        let req: Value = serde_json::from_slice(&frames.try_recv().unwrap()[4..]).unwrap();
        assert_eq!(req["method"], crate::core_catalog::ARTWORK);
        assert_eq!(req["args"], json!([[a,b]]));
        let ticket = req["id"].as_str().unwrap();
        wire.complete_request(ticket);
        c.response(&ui, &wire, ticket, true, &json!({"products":rows}), None);
    };
    c.navigate_live(&ui, &wire, "home");
    answer(&mut c, json!([]));
    let later = std::time::Instant::now() + Duration::from_secs(5);
    c.advance_installed_art_retry_at(&ui, &wire, later);
    assert!(frames.try_recv().is_err());
    c.navigate_live(&ui, &wire, "library");
    c.advance_installed_art_retry_at(&ui, &wire, later);
    answer(&mut c, json!([{"productId":a,"posterUrl":cover}]));
    for page in ["library", "home", "library", "library"] {
        c.navigate_live(&ui, &wire, page);
        c.advance_installed_art_retry_at(&ui, &wire, later + Duration::from_secs(10));
        assert!(frames.try_recv().is_err());
    }
    let card = |key: &str| ui.get_library_rows().iter()
        .find_map(|row| row.cards.iter().find(|c| c.key.as_str() == key)).unwrap();
    assert!(card("a").loaded);
    assert!(!card("b").loaded);
}

#[test]
fn failed_saved_cover_fetches_exact_alternate_without_an_input_event() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(ScenePlatform { window, clock })).unwrap();
    let ui = crate::generated::App::new().unwrap();
    let (wire, frames) = crate::wire::Wire::capturing_for_tests();
    let mut c = Controller::new(crate::i18n::Lang::new("en"));
    c.implemented.push(crate::core_catalog::ARTWORK.into());
    let id = "9NV8BWGH15GN";
    let broken = "data:image/png;base64,AAAA";
    let backup = "https://store-images.s-microsoft.com/image/alternate";
    c.images().insert_fixture(
        format!("nexus-thumb:{backup}"),
        slint::Image::from_rgba8(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(80, 120)),
    );
    c.page = "library".into();
    c.apply_snapshot(
        &ui,
        &json!({"settings":{"firstRunCompleted":true},"games":[
            {"id":"a","title":"A","storeId":id.to_ascii_lowercase(),"coverUrl":broken,"installState":"ready"},
            {"id":"b","title":"B","coverUrl":broken,"installState":"ready"}
        ]}),
    );
    c.initial(&ui, &wire);
    assert!(frames.try_recv().is_err());
    let start = std::time::Instant::now();
    let frame = loop {
        c.poll_artwork(&ui);
        c.advance_installed_art_retry(&ui, &wire);
        if let Ok(frame) = frames.try_recv() {
            break frame;
        }
        assert!(start.elapsed() < Duration::from_secs(3));
        std::thread::yield_now();
    };
    let req: Value = serde_json::from_slice(&frame[4..]).unwrap();
    assert_eq!(req["method"], crate::core_catalog::ARTWORK);
    assert_eq!(req["args"], json!([[id]]));
    let ticket = req["id"].as_str().unwrap();
    wire.complete_request(ticket);
    c.response(
        &ui,
        &wire,
        ticket,
        true,
        &json!({"products":[{"productId":id,"coverUrl":backup}]}),
        None,
    );
    for _ in 0..10 {
        c.poll_artwork(&ui);
        c.advance_installed_art_retry(&ui, &wire);
        c.paint(&ui);
    }
    let card = |key: &str| ui.get_library_rows().iter()
        .find_map(|row| row.cards.iter().find(|c| c.key.as_str() == key)).unwrap();
    assert_eq!(card("a").art.size().height, 120);
    assert!(!card("b").loaded);
    assert!(frames.try_recv().is_err());
}

#[test]
fn scroll_distinct_covers_without_extra_input() {
    use serde_json::json;
    use slint::{platform::WindowEvent, LogicalPosition, Model};
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(ScenePlatform {
        window: window.clone(),
        clock: clock.clone(),
    }))
    .unwrap();
    let ui = crate::generated::App::new().unwrap();
    window.set_size(PhysicalSize::new(1920, 1080));
    ui.show().unwrap();
    let ctrl = Rc::new(RefCell::new(Controller::new(crate::i18n::Lang::new("en"))));
    let (wire, _requests) = crate::wire::Wire::capturing_for_tests();
    let state = ctrl.clone();
    let weak = ui.as_weak();
    ui.on_intent(move |action, target, value| {
        if let Some(ui) = weak.upgrade() {
            state.borrow_mut().intent(
                &ui,
                &wire,
                "fixture",
                &crate::domain::connection::Connection::Ready,
                &action,
                &target,
                &value,
            );
        }
    });
    let mut buffer = vec![Rgb8Pixel::default(); 1920 * 1080];
    let mut frame = || {
        clock.set(clock.get() + Duration::from_millis(80));
        slint::platform::update_timers_and_animations();
        ctrl.borrow_mut().poll_artwork(&ui);
        window.draw_if_needed(|r| {
            r.render(&mut buffer, 1920);
        });
    };
    use base64::Engine as _;
    let games=(0..400).map(|i| {
        let color = image::Rgba([(i*71) as u8, (i*37) as u8, (127+i/4) as u8, 255]);
        let mut bytes=std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(32,40,color).write_to(&mut bytes,image::ImageFormat::Png).unwrap();
        let url=format!("data:image/png;base64,{}",base64::engine::general_purpose::STANDARD.encode(bytes.into_inner()));
        json!({"id":format!("game-{i}"),"title":format!("Game {i:04}"),"coverUrl":url,"installState":"ready"})
    }).collect::<Vec<_>>();
    {
        let mut c = ctrl.borrow_mut();
        c.apply_snapshot(
            &ui,
            &json!({"settings":{"firstRunCompleted":true},"games":games}),
        );
        c.navigate(&ui, "library");
    }
    for _ in 0..5 {
        frame();
    }
    for i in 0..76 {
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(1150., 580.),
            delta_x: 0.,
            delta_y: if i < 40 { -415. } else { 415. },
        });
        frame();
        if [3, 39, 75].contains(&i) {
            // No clicks, scrolling or snapshots to make the view repaint.
            let start = std::time::Instant::now();
            for _ in 0..10 {
                frame();
            }
            let (first, last) = ctrl.borrow().library_art_rows;
            if i == 39 {
                assert!(first > 40);
            } else {
                assert!(first < 10);
            }
            let ready = || {
                ui.get_library_rows()
                    .iter()
                    .enumerate()
                    .all(|(index, row)| {
                        row.cards
                            .iter()
                            .all(|c| c.loaded == (first..=last).contains(&index))
                    })
            };
            while !ready() && start.elapsed() < Duration::from_secs(3) {
                frame();
                std::thread::yield_now();
            }
            assert!(ready(), "missing texture after idle at {first}..={last}");
            eprintln!(
                "idle {i}: rows {first}..={last} cached {}",
                ctrl.borrow().images_ready_count()
            );
            assert!(ctrl.borrow().images_ready_count() <= 256);
            save(&ui, &format!("idle-{i}"));
        }
    }
}

// A model assertion alone misses a stale Slint repeater. Complete a thumbnail
// between the wheel event and the next draw, then check the rendered pixels.
fn grid_cover_during_scroll(page: &str, width: u32) {
    use base64::Engine as _;
    use i_slint_core::input::{BackendMouseEvent, TouchPhase};
    use slint::platform::WindowEvent;
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    let clock = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(ScenePlatform {
        window: window.clone(),
        clock: clock.clone(),
    }))
    .unwrap();
    let ui = crate::generated::App::new().unwrap();
    window.set_size(PhysicalSize::new(width, 1083));
    ui.show().unwrap();
    let ctrl = Rc::new(RefCell::new(Controller::new(crate::i18n::Lang::new("en"))));
    let state = ctrl.clone();
    let (wire, _requests) = crate::wire::Wire::capturing_for_tests();
    let weak = ui.as_weak();
    ui.on_intent(move |action, target, value| {
        if let Some(ui) = weak.upgrade() {
            state.borrow_mut().intent(
                &ui,
                &wire,
                "fixture",
                &Connection::Ready,
                &action,
                &target,
                &value,
            );
        }
    });
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(80, 80, image::Rgba([255, 0, 255, 255]))
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    let cover = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes.into_inner())
    );
    {
        let mut c = ctrl.borrow_mut();
        let games = (0..48)
            .map(|i| {
                json!({"id":format!("game-{i}"),"title":format!("Game {i:03}"),
                    "installState":"ready","coverUrl":if i == 0 {cover.as_str()} else {""}})
            })
            .collect::<Vec<_>>();
        c.apply_snapshot(
            &ui,
            &json!({"settings":{"firstRunCompleted":true},"games":games}),
        );
        let products = (0..80)
            .map(|i| {
                json!({"productId":format!("9{i:011}"),"title":format!("Game {i:03}"),
                    "posterUrl":if i == 0 {cover.as_str()} else {""}})
            })
            .collect::<Vec<_>>();
        c.store.browse = Some(crate::domain::json::Json::from_value(
            &json!({"products":products}),
        ));
        c.navigate(&ui, page);
    }
    let mut buffer = vec![Rgb8Pixel::default(); width as usize * 1083];
    let mut draw = || {
        window.draw_if_needed(|r| {
            r.render(&mut buffer, width as usize);
        });
        buffer
            .chunks_exact(width as usize)
            .map(|row| {
                row[300..465]
                    .iter()
                    .filter(|p| p.r > 240 && p.g < 15 && p.b > 240)
                    .count()
            })
            .sum::<usize>()
    };
    let advance = || {
        clock.set(clock.get() + Duration::from_millis(80));
        slint::platform::update_timers_and_animations();
    };
    let wheel = |dy| {
        // Public PointerScrolled uses Cancelled (instant jump), unlike a
        // Winit wheel, which animates the viewport across timer callbacks.
        ui.window()
            .dispatch_event(WindowEvent::internal(BackendMouseEvent::Wheel {
                position: i_slint_core::lengths::LogicalPoint::new(1150., 580.),
                delta_x: 0.,
                delta_y: dy,
                phase: TouchPhase::Moved,
            }))
    };
    for _ in 0..4 {
        advance();
        assert_eq!(draw(), 0);
    }
    wheel(-60.);
    // Let Slint advance the animated viewport before delivering the result.
    advance();
    let loaded = || {
        if page == "library" {
            ui.get_library_rows()
                .row_data(0)
                .unwrap()
                .cards
                .row_data(0)
                .unwrap()
                .loaded
        } else {
            ui.get_store_rows()
                .row_data(0)
                .unwrap()
                .cards
                .row_data(0)
                .unwrap()
                .loaded
        }
    };
    let start = std::time::Instant::now();
    while !loaded() && start.elapsed() < Duration::from_secs(3) {
        ctrl.borrow_mut().poll_artwork(&ui);
        std::thread::yield_now();
    }
    assert!(loaded());
    for _ in 0..5 {
        advance();
        draw();
    }
    assert!(
        draw() > 10_000,
        "{page}: loaded first cover never reached the scene"
    );
    for _ in 0..2 {
        wheel(-1550.);
        for _ in 0..4 {
            advance();
            draw();
        }
        assert!(!loaded());
        for _ in 0..17 {
            wheel(100.);
            advance();
            draw();
        }
        for _ in 0..4 {
            advance();
            draw();
        }
        assert!(loaded());
        assert!(
            draw() > 10_000,
            "{page}: cached first cover disappeared on return"
        );
    }

    // Measure the solid fixture after it re-enters the viewport. A rounded
    // border alone still lets the square image leak at all four corners.
    let stride = width as usize;
    let is_art = |p: &Rgb8Pixel| p.r > 240 && p.g < 15 && p.b > 240;
    let top = buffer.chunks_exact(stride).position(|row| is_art(&row[380])).unwrap();
    let bottom = buffer.chunks_exact(stride).rposition(|row| is_art(&row[380])).unwrap();
    let middle = &buffer[(top + bottom) / 2 * stride..][..stride];
    let left = middle.iter().position(is_art).unwrap();
    let right = middle.iter().rposition(is_art).unwrap();
    for y in [top, bottom] {
        for x in [left, right] {
            assert!(!is_art(&buffer[y * stride + x]), "{page}: square corner at {x},{y}");
        }
    }
    let edge = |pixels: &[Rgb8Pixel]| (top - 8..top + 2)
        .map(|y| pixels[y * stride + 380]).collect::<Vec<_>>();
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(380., (top + 20) as f32),
    });
    advance();
    window.draw_if_needed(|r| { r.render(&mut buffer, stride); });
    let hovered = edge(&buffer);
    assert_eq!(&hovered[6..8], &[Rgb8Pixel::new(255, 255, 255); 2]);
    assert!(hovered[..7].windows(2).all(|p| p[0].r < p[1].r), "{page}: one outward fade");
    ui.window().dispatch_event(WindowEvent::PointerExited);
    let focus = ui.global::<crate::generated::Focus>();
    focus.set_focused(if page == "library" {
        ui.get_library_rows().row_data(0).unwrap().cards.row_data(0).unwrap().focus_id
    } else {
        ui.get_store_rows().row_data(0).unwrap().cards.row_data(0).unwrap().focus_id
    });
    focus.set_pad(true);
    advance();
    window.draw_if_needed(|r| { r.render(&mut buffer, stride); });
    assert_eq!(edge(&buffer), hovered, "{page}: hover and pad differ");
}

#[test]
fn library_cover_during_scroll() {
    grid_cover_during_scroll("library", 2000);
}

#[test]
fn store_cover_during_scroll() {
    grid_cover_during_scroll("store", 2240);
}

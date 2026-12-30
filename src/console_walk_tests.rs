use crate::domain::json::Json;

fn notes_pad_walk(width: u32, height: u32) {
    use crate::{generated::{PadScroll, PadScrollLayer}, release_notes::Source};
    let mut w = Walk::new(width, height);
    let page = "release-notes";
    let rows = (1..=16).map(|day| json!({
        "tag_name":format!("native-v0.6.{day}"),"draft":false,"prerelease":false,
        "published_at":format!("2026-12-{day:02}T00:00:00Z"),
        "body":"## Changes\n\n".to_owned() + &"- A long entry to exercise the reader viewport.\n".repeat(80)
    })).collect::<Vec<_>>();
    {
        let mut c = w.host.controller.borrow_mut();
        c.release_notes.fixture(Source::Launcher, &serde_json::to_vec(&rows).unwrap());
        c.page = "settings".into();
        c.paint(&w.ui);
    }
    w.draw();
    w.host.controller.borrow_mut().focus_moved(&w.ui, 6128);
    w.draw();
    w.expect("settings", 6128);
    w.press(ACCEPT);
    w.expect(page, 6400);
    w.press(UP);
    w.expect(page, 6360);
    w.press(RIGHT);
    w.press(ACCEPT);
    assert!(w.ui.get_release_notes().filters.row_data(1).unwrap().active);
    w.press(DOWN);
    w.expect(page, 6400);
    let stick = PadFrame { right_y: 1., ..Default::default() };
    w.sample(stick, Duration::from_millis(160));
    assert_eq!(w.ui.global::<PadScroll>().get_layer(), PadScrollLayer::NotesList);
    for id in 6401..=6415 {
        w.press(DOWN);
        w.expect(page, id);
    }
    w.capture("notes-archive");
    w.press(ACCEPT);
    w.expect(page, 6353);
    assert_eq!(w.ui.get_release_notes().selected_index, 15);
    assert_eq!(w.ui.get_notes_list_visible(), width > 1280);
    let link_y = |walk: &Walk| walk.host.controller.borrow().registry.rect(6352).unwrap().top;
    let start = link_y(&w);
    w.press(DOWN);
    let stepped = link_y(&w);
    assert!(stepped < start);
    w.sample(PadFrame { right_y: 1., ..Default::default() }, Duration::from_millis(240));
    assert_eq!(w.ui.global::<PadScroll>().get_layer(), PadScrollLayer::NotesDetail);
    assert!(link_y(&w) < stepped);
    w.capture("notes-reader");
    for button in [4, 5, OPTIONS, ACCEPT] {
        w.press(button);
        w.expect(page, 6353);
    }
    w.press(RIGHT);
    w.expect(page, 6352);
    w.press(LEFT);
    w.expect(page, 6353);
    w.press(LEFT);
    w.expect(page, 6415);
    w.press(RIGHT);
    w.expect(page, 6353);
    w.press(BACK);
    w.expect(page, 6415);
    w.press(BACK);
    w.expect("settings", 6128);
}

#[test]
fn notes_pad_route_wide() { notes_pad_walk(1440, 900); }

#[test]
fn notes_pad_route_compact() { notes_pad_walk(1280, 800); }

fn sample_art(i: u8) -> slint::Image {
    let mut image = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(320, 200);
    for (n, p) in image.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = ((n % 320) as f32, (n / 320) as f32);
        let phase = i as f32 * 0.8;
        let hills = (x / 39. + phase).sin() * 23. + (x / 18.).cos() * 9.;
        let value = if y > 145. + hills {
            [19, 40 + i * 4, 51]
        } else if y > 110. + hills * 0.8 {
            [41, 80 + i * 6, 110]
        } else if (x - 60. - phase * 30.).hypot(y - 56.) < 24. {
            [255, 238, 180]
        } else {
            [80 + 12 * i, 100 + y as u8 / 2, 172 - 10 * i]
        };
        *p = Rgb8Pixel {
            r: value[0],
            g: value[1],
            b: value[2],
        };
    }
    slint::Image::from_rgb8(image)
}

fn store_walk(width: u32, height: u32) {
    let mut w = Walk::new(width, height);
    w.press(DOWN);
    w.press(DOWN);
    w.expect("store", 1103);
    {
        let mut c = w.host.controller.borrow_mut();
        c.store.chart_indices = vec![0, 1, 2];
        c.images()
            .insert_fixture("fixture:hero".into(), sample_art(1));
        c.store.featured = Some(Json::from_value(
            &json!({"products":[{"productId":"NBA000000001","title":"NBA fixture","heroUrl":"fixture:hero"},{"productId":"TWO000000002","title":"Second"},{"productId":"TRE000000003","title":"Third"}]}),
        ));
        c.store.browse = Some(Json::from_value(
            &json!({"products":(0..20).map(|i|json!({"productId":format!("AAA{i:09}"),"title":if i==0{"Minecraft fixture".into()}else{format!("Game {i}")},"installability":"supported"})).collect::<Vec<_>>()}),
        ));
        c.paint(&w.ui);
    }
    w.draw();
    w.capture("store-start");
    w.press(LEFT);
    w.expect("store", 1103);
    w.sample(
        PadFrame {
            left_x: -0.9,
            ..Default::default()
        },
        Duration::from_millis(16),
    );
    w.expect("store", 1103);
    w.sample(PadFrame::default(), Duration::from_millis(16));
    w.press(RIGHT);
    w.capture("store-entry");
    w.expect("store", 3100);
    w.press(ACCEPT);
    assert!(w.ui.get_detail_open());
    assert_eq!(w.host.controller.borrow().detail.product_id, "NBA000000001");
    w.press(BACK);
    w.expect("store", 3100);
    if width == 800 {
        // The two visible alternatives now sit below the hero.
        w.press(DOWN);
        w.expect("store", 3106);
        w.press(RIGHT);
        w.expect("store", 3107);
        w.press(LEFT);
        w.expect("store", 3106);
    } else {
        w.press(RIGHT);
        w.expect("store", 3106);
        w.press(DOWN);
        w.expect("store", 3107);
        w.press(LEFT);
        w.expect("store", 3100);
    }
    w.press(DOWN);
    w.visible();
    let origin = w.at();
    assert!(origin >= 3110 && origin < 3400);
    w.press(ACCEPT);
    assert!(w.ui.get_detail_open());
    w.press(BACK);
    w.expect("store", origin);
    let left = || PadFrame {
        left_x: -0.85,
        left_y: 0.14,
        ..Default::default()
    };
    for t in [
        Duration::from_millis(16),
        REPEAT_FIRST,
        REPEAT_NEXT,
        REPEAT_NEXT,
    ] {
        w.sample(left(), t);
        assert_ne!(w.at(), 1103);
    }
    w.sample(PadFrame::default(), Duration::from_millis(16));
    let remembered = w.at();
    w.press(BACK);
    w.expect("store", 1103);
    w.sample(
        PadFrame {
            left_x: 0.85,
            ..Default::default()
        },
        Duration::from_millis(16),
    );
    w.expect("store", remembered);
    w.sample(PadFrame::default(), Duration::from_millis(16));
    let back = || {
        let mut f = PadFrame::default();
        f.buttons[BACK] = true;
        f
    };
    w.sample(back(), Duration::from_millis(16));
    w.expect("store", 1103);
    w.sample(back(), REPEAT_FIRST);
    w.expect("store", 1103);
    w.sample(PadFrame::default(), Duration::from_millis(16));
    w.press(BACK);
    w.expect("home", 1101);
}
#[test]
fn console_walk_store_wide() {
    store_walk(2000, 1079);
}
#[test]
fn console_walk_store_narrow() {
    store_walk(800, 720);
}

fn gallery_walk(width: u32, height: u32) {
    let mut w = Walk::new(width, height);
    {
        let mut c = w.host.controller.borrow_mut();
        c.implemented.push("game-achievements".into());
        c.apply_snapshot(&w.ui,&json!({"settings":{"firstRunCompleted":true},"games":[{"id":"bioshock","title":"BioShock Infinite","path":"/inert/game","installState":"ready","storeId":"AAA000000001"}]}));
    }
    w.draw();
    w.press(DOWN);
    w.press(RIGHT);
    let origin = w.at();
    w.press(ACCEPT);
    assert!(w.ui.get_detail_open());
    {
        let mut c = w.host.controller.borrow_mut();
        let urls = (0..7)
            .map(|i| format!("fixture:gallery:{i}"))
            .collect::<Vec<_>>();
        for (i, url) in urls.iter().enumerate() {
            c.images()
                .insert_fixture(format!("nexus-gallery-thumb:{url}"), sample_art(i as u8));
        }
        c.detail.metadata = Some(Json::from_value(
            &json!({"description":"A city floats above the clouds. Explore a skyline of towers and gardens, follow the path across the bridges and uncover the history of the city. ".repeat(7),"screenshots":urls,"publisher":"Publisher","developer":"Studio"}),
        ));
        let items=(0..8).map(|i|json!({"id":format!("a{i}"),"name":format!("Achievement {i}"),"state":"locked","gamerscore":10})).collect::<Vec<_>>();
        c.detail.achievements = Some(Json::from_value(
            &json!({"status":"available","items":items}),
        ));
        c.paint(&w.ui);
    }
    w.draw();
    let count = w.ui.get_detail_gallery().row_count();
    assert_eq!(
        count,
        match width {
            800 => 2,
            2000 => 4,
            _ => 6,
        }
    );
    for _ in 0..8 {
        if w.at() == 7220 {
            break;
        }
        w.press(DOWN);
    }
    w.capture("detail-read-more");
    w.expect("library", 7220);
    w.press(DOWN);
    w.capture("detail-down");
    let down = w.at();
    w.press(LEFT);
    w.capture("detail-left");
    assert_eq!(down, 7300);
    w.expect("library", 7300);
    w.press(RIGHT);
    w.expect("library", 7301);
    w.press(ACCEPT);
    assert!(w.ui.get_gallery_open());
    assert_eq!(w.ui.get_gallery_index(), 1);
    for index in [2, 3, 4, 5, 6, 0] {
        w.press(RIGHT);
        assert_eq!(w.ui.get_gallery_index(), index);
        assert!(w.ui.get_gallery_current_loaded());
    }
    w.press(LEFT);
    assert_eq!(w.ui.get_gallery_index(), 6);
    w.capture("viewer-seven");
    let mut back = PadFrame::default();
    back.buttons[BACK] = true;
    w.sample(back.clone(), Duration::from_millis(16));
    w.expect("library", 7301);
    assert!(!w.ui.get_gallery_open());
    w.sample(back, REPEAT_FIRST);
    w.expect("library", 7301);
    w.sample(PadFrame::default(), Duration::from_millis(16));
    for i in 2..count {
        w.press(RIGHT);
        w.expect("library", 7300 + i as i32);
    }
    let side = width > 800;
    w.press(if side { RIGHT } else { DOWN });
    w.expect("library", 7221);
    w.press(if side { LEFT } else { UP });
    w.expect("library", if side { 7299 + count as i32 } else { 7300 });
    w.press(UP);
    w.expect("library", 7220);
    w.press(BACK);
    w.expect("library", origin);
    assert!(!w.ui.get_detail_open());
    w.press(BACK);
    w.expect("library", 1102);
}
#[test]
fn console_walk_gallery_wide() {
    gallery_walk(2000, 1079);
}
#[test]
fn console_walk_gallery_narrow() {
    gallery_walk(800, 720);
}
#[test]
fn console_walk_gallery_max() {
    gallery_walk(2880, 1440);
}

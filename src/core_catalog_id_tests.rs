use super::*;

const KOTOR: &str = "BS8LFD7729CL";
const CONKER: &str = "BVFB8CBS75R6";

fn search(query: &str, first: bool, rows: io::Result<Value>, offer: &Value) -> io::Result<Value> {
    search_page(query, "US", first, rows, |items| {
        normalized_with(items, "US", false, |ids| {
            Ok(ids.iter().map(|&id| json!({"productId":id,"productType":"Game",
                "publicOffer":if id == KOTOR { offer.clone() } else { json!({"paidOrUnknown":true}) }})).collect())
        })
    })
}

#[test]
fn exact_search_preserves_text_cursor_and_never_grants_rights() {
    let rows = json!({"productsList":[{"productId":CONKER}],"hasMorePages":true,"cursor":"next+1="});
    let paid = json!({"paidOrUnknown":true});
    let result = search("bs8lfd7729cl", true, Ok(rows.clone()), &paid).unwrap();
    assert_eq!(result["products"], json!([{"productId":KOTOR},{"productId":CONKER}]));
    assert_eq!(result["query"], "bs8lfd7729cl");
    assert_eq!(result["cursor"], "next+1=");
    for (q, first) in [(KOTOR, false), ("Knights", true), ("BS8LFD7729C!", true)] {
        let result = search(q, first, Ok(rows.clone()), &paid).unwrap();
        assert_eq!(result["products"], json!([{"productId":CONKER}]));
    }
    assert_eq!(search(KOTOR, true, Err(unavailable()), &paid).unwrap()["products"], json!([{"productId":KOTOR}]));
    let already = json!({"productsList":[{"productId":CONKER},{"productId":"bs8lfd7729cl"}]});
    assert_eq!(search(KOTOR, true, Ok(already), &paid).unwrap()["products"], result["products"]);
    let fallback = search_page("abcdefghijkl", "US", true, Ok(rows), |items| {
        if items[0]["productId"] == CONKER { Ok(items.to_vec()) } else { Err(unavailable()) }
    }).unwrap();
    assert_eq!(fallback["products"], json!([{"productId":CONKER}]));
}

#[test]
fn exact_search_keeps_demo_trial_free_and_type_filters() {
    for offer in [json!({"blocked":true}), json!({"free":true})] {
        assert_eq!(search(KOTOR, true, Ok(json!({"productsList":[]})), &offer).unwrap()["products"], json!([]));
    }
    for row in [json!({"productId":KOTOR,"isDemo":true}), json!({"productId":KOTOR,"isTrial":true}),
        json!({"productId":KOTOR,"isGame":false})] {
        assert_eq!(search(KOTOR, true, Ok(json!({"productsList":[row]})), &json!({})).unwrap()["products"], json!([]));
    }
    let filtered = normalized_with(&[json!({"productId":KOTOR})], "US", false, |_| {
        Ok(vec![json!({"productId":KOTOR,"productType":"Durable"})])
    }).unwrap();
    assert!(filtered.is_empty());
}

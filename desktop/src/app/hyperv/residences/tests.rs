use super::{Panel, json, parse_lines, probe};
#[test]
fn an_in_flight_check_does_not_follow_the_selection_or_overwrite_a_draft() {
    let mut panel = Panel::default();
    let mut lines = parse_lines("demo.invalid:1080:u:a\ndemo.invalid:1080:u:b").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    panel.running = Some((lines.remove(0), rx));
    assert!(panel.busy() && !panel.poll());
    assert!(panel.report(&lines[0]).is_none());
    tx.send(json!({"error":"exit"})).unwrap();
    assert!(panel.poll() && !panel.busy());
    assert!(panel.report(&lines[0]).is_none());
    assert_eq!(panel.results[0].0.password, "a");
}

#[test]
fn association_alone_never_claims_datagram_delivery() {
    let mut data =
        json!({"ip":"192.0.2.3","timezone":"Etc/UTC","path":"direct","udp":"associated"});
    assert!(probe::udp(&data).contains("未核实"));
    assert!(!probe::outcome(&data).1);
    data["udp"] = json!("different");
    assert!(probe::outcome(&data).1);
    data["udp"] = json!("rejected");
    assert!(probe::udp(&data).contains("拒绝"));
    assert!(!probe::outcome(&data).1);
    data["error"] = json!("residential_auth_rejected");
    assert!(probe::outcome(&data).0.contains("认证被拒绝"));
    assert!(probe::outcome(&json!({})).1);
}

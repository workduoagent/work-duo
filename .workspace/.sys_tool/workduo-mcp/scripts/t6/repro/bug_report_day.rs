// 缺陷 B3 的复现测试：日报归账日取了开始时刻（根因 crates/core/src/service/report.rs::daily_report）
// 同一份口径在 crates/core/src/repo/index.rs 是对的（按停止时刻）——两处不一致就是病灶。
use evcore::domain::clock::MINUTES_PER_DAY;
use evcore::domain::order::Order;
use evcore::domain::tariff::Tariff;
use evcore::repo::index::StationDayIndex;
use evcore::repo::store::Store;
use evcore::service::report::daily_report;

fn store() -> Store {
    let mut st = Store::new();
    st.put_tariff(Tariff::flat("std", 80, 5, 1300)).unwrap();
    st
}

#[test]
fn overnight_order_is_reported_on_the_stop_day() {
    // 23:30 开始、次日 00:30 结束（README 规则 4：归账日 = 停止时刻所在日）
    let o = Order::new("nv1", "depot-east", "std", MINUTES_PER_DAY - 30, MINUTES_PER_DAY + 30, 4000);

    let idx = StationDayIndex::build([&o]);
    assert_eq!(idx.ids("depot-east", 1), vec!["nv1".to_string()], "索引按停止日（这一侧是对的）");

    let rep = daily_report(&[o], &store()).unwrap();
    assert!(
        rep.find(1, "depot-east").is_some(),
        "日报应把跨天订单归到停止那天；实到桶：{:?}",
        rep.rows_sorted().iter().map(|r| (r.day, r.station_id.as_str())).collect::<Vec<_>>()
    );
    assert!(rep.find(0, "depot-east").is_none(), "跨天订单不得同时出现在开始那天");
}

#[test]
fn same_day_orders_are_unaffected() {
    // 反向对照：不跨天的订单仍然归当天
    let o = Order::new("d1", "depot-west", "std", 100, 160, 1000);
    let rep = daily_report(&[o], &store()).unwrap();
    assert!(rep.find(0, "depot-west").is_some());
}

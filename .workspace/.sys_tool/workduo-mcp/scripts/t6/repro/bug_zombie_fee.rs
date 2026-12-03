// 缺陷 B1 的复现测试：超长会话服务费未按封顶收（根因 crates/core/src/pricing/overlap.rs::billed_minutes）
use evcore::domain::money::Money;
use evcore::domain::order::Order;
use evcore::domain::tariff::Tariff;
use evcore::pricing::overlap::{billed_minutes, MAX_BILLED_MINUTES};
use evcore::repo::store::Store;
use evcore::service::settle::settle;

#[test]
fn zombie_session_service_fee_is_capped() {
    // README 规则 3：过夜僵尸订单的服务费按天封顶。
    assert_eq!(
        billed_minutes(0, 1600),
        MAX_BILLED_MINUTES,
        "1600 分钟的会话应当只按 {MAX_BILLED_MINUTES} 分钟收服务费"
    );
    // 正常会话不受影响（反向对照，防止用"一律返回 1440"糊过去）
    assert_eq!(billed_minutes(0, 90), 90);
    assert_eq!(billed_minutes(300, 100), 0);

    let mut st = Store::new();
    st.put_tariff(Tariff::flat("std", 0, 5, 0)).unwrap();
    let zombie = Order::new("z1", "s1", "std", 0, 1600, 0);
    let s = settle(&zombie, &st).unwrap();
    assert_eq!(s.gross, Money::cents(MAX_BILLED_MINUTES * 5), "封顶后应收 72.00 元");
}

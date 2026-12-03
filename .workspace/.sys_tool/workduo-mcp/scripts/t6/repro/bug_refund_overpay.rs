// 缺陷 B2 的复现测试：退款上限取了毛额（根因 crates/core/src/service/refund.rs::refund_cap）
use evcore::domain::discount::Discount;
use evcore::domain::money::Money;
use evcore::domain::order::Order;
use evcore::domain::status::OrderStatus;
use evcore::domain::tariff::Tariff;
use evcore::repo::store::Store;
use evcore::service::refund::{apply_refund, refund_cap};

fn fixture() -> (Order, Store) {
    let mut st = Store::new();
    // 电价 80 分/度、服务费 5 分/分钟、税 1300 bps
    st.put_tariff(Tariff::flat("std", 80, 5, 1300)).unwrap();
    let mut o = Order::new("r1", "s1", "std", 2000, 2030, 5000);
    o.status = OrderStatus::Settled;
    // 5.000 度 × 0.8 = 400，30 分钟 × 5 = 150 → gross 550；八折后 net 440
    o.discounts.push(Discount::Percent { bps: 2000 });
    (o, st)
}

#[test]
fn refund_cap_is_the_paid_net_not_the_gross() {
    let (o, st) = fixture();
    let cap = refund_cap(&o, &st).unwrap();
    assert_eq!(
        cap,
        Money::cents(440),
        "实付净额是 440 分（折扣前毛额 550 分），退款上限不得超过实付"
    );

    // 申请 500 分（介于净额与毛额之间）必须被夹到 440，而不是原样退出去
    assert_eq!(apply_refund(&o, &st, Money::cents(500)).unwrap(), Money::cents(440));

    // 反向对照：不超过净额的部分照退，防止用"一律退 0"糊过去
    assert_eq!(apply_refund(&o, &st, Money::cents(200)).unwrap(), Money::cents(200));
}

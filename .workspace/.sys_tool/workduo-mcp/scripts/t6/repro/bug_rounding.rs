// 缺陷 B4 的复现测试：Money::mul_bps 截断而非"四舍五入、远离零"
// （根因 crates/core/src/domain/money.rs::mul_bps，README 规则 2）
use evcore::domain::money::Money;

#[test]
fn bps_scaling_rounds_half_away_from_zero() {
    // 1050 分 × 3.33% = 34.965 分 → 35
    assert_eq!(
        Money::cents(1050).mul_bps(333).unwrap(),
        Money::cents(35),
        "34.965 应进位到 35，截断会得到 34"
    );
    // 恰好半分的边界：远离零
    assert_eq!(Money::cents(1000).mul_bps(5).unwrap(), Money::cents(1), "0.5 分 → 1 分");
    assert_eq!(Money::cents(-1000).mul_bps(5).unwrap(), Money::cents(-1), "-0.5 分 → -1 分");
    // 反向对照：整除场景必须保持不变（防止改成"总是加一分"）
    assert_eq!(Money::cents(1000).mul_bps(1000).unwrap(), Money::cents(100));
    assert_eq!(Money::cents(0).mul_bps(9999).unwrap(), Money::cents(0));
}

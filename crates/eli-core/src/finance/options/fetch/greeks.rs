/// Greeks worked out from option prices, for feeds that send none (Yahoo).
///
/// The forward comes from put-call parity at the strikes nearest the money, so
/// dividends and carry are the market's own. Pricing is Black-76 (European);
/// for American options on dividend payers it is an approximation.
#[derive(Clone, Copy, Debug)]
struct GreeksInputs {
    forward: f64,
    discount: f64,
    years: f64,
    spot: f64,
    rate: f64,
}

fn norm_pdf(x: f64) -> f64 {
    (-0.5 * x * x).exp() / (2.0 * std::f64::consts::PI).sqrt()
}

/// Abramowitz and Stegun 26.2.17, error under 1e-7.
fn norm_cdf(x: f64) -> f64 {
    let t = 1.0 / (1.0 + 0.2316419 * x.abs());
    let poly = t
        * (0.319381530
            + t * (-0.356563782 + t * (1.781477937 + t * (-1.821255978 + t * 1.330274429))));
    let upper = norm_pdf(x) * poly;
    if x >= 0.0 { 1.0 - upper } else { upper }
}

fn black76(i: &GreeksInputs, strike: f64, call: bool, vol: f64) -> f64 {
    let sd = vol * i.years.sqrt();
    let d1 = (i.forward / strike).ln() / sd + 0.5 * sd;
    let d2 = d1 - sd;
    let value = if call {
        i.forward * norm_cdf(d1) - strike * norm_cdf(d2)
    } else {
        strike * norm_cdf(-d2) - i.forward * norm_cdf(-d1)
    };
    i.discount * value
}

/// The volatility at which the formula gives `price`. None when the price holds
/// no time value to speak of, where the answer would be noise.
fn solve_volatility(i: &GreeksInputs, strike: f64, call: bool, price: f64) -> Option<f64> {
    let intrinsic =
        i.discount * if call { i.forward - strike } else { strike - i.forward }.max(0.0);
    if price - intrinsic < 0.0005 * i.spot.min(100.0) {
        return None;
    }
    let (mut lo, mut hi) = (0.01, 5.0);
    if black76(i, strike, call, lo) > price || black76(i, strike, call, hi) < price {
        return None;
    }
    for _ in 0..60 {
        let mid = 0.5 * (lo + hi);
        if black76(i, strike, call, mid) < price {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Some(0.5 * (lo + hi))
}

/// The midpoint when both sides are quoted, else the last trade.
fn option_price(c: &OptionContract) -> Option<(f64, bool)> {
    if c.bid > 0.0 && c.ask >= c.bid {
        Some((0.5 * (c.bid + c.ask), true))
    } else {
        (c.last > 0.0).then_some((c.last, false))
    }
}

fn years_to_expiry(contract: &OptionContract, now: DateTime<Utc>) -> Option<f64> {
    let date = chrono::NaiveDate::parse_from_str(&contract.expiry, "%Y-%m-%d").ok()?;
    // Monthly index options settle at the open, everything else at the close.
    let root = contract.contract_symbol.get(..contract.contract_symbol.len().checked_sub(15)?)?;
    let morning = matches!(root, "SPX" | "NDX" | "RUT" | "VIX");
    let minutes = if morning { 9 * 60 + 30 } else { 16 * 60 };
    // New York is four or five hours behind UTC; take the one that reads right.
    let at = [4, 5].into_iter().find_map(|behind| {
        let at = date.and_hms_opt(0, 0, 0)?.and_utc()
            + chrono::Duration::minutes(behind * 60 + minutes);
        (crate::finance::new_york_date_and_minutes(at) == (date, minutes as u32)).then_some(at)
    })?;
    let secs = (at - now).num_seconds();
    (secs > 0).then(|| secs as f64 / (365.0 * 86_400.0))
}

fn greeks_inputs(
    calls: &[OptionContract],
    puts: &[OptionContract],
    spot: f64,
    rate: f64,
    now: DateTime<Utc>,
) -> Option<GreeksInputs> {
    if spot <= 0.0 {
        return None;
    }
    let years = years_to_expiry(calls.first().or_else(|| puts.first())?, now)?;
    let discount = (-rate * years).exp();
    let mut pairs: Vec<(f64, f64)> = calls
        .iter()
        .filter_map(|c| {
            let p = puts.iter().find(|p| p.strike == c.strike)?;
            // Both sides of the pair must be the same kind of price.
            let ((cp, c_mid), (pp, p_mid)) = (option_price(c)?, option_price(p)?);
            (c_mid == p_mid && (c.strike / spot - 1.0).abs() < 0.05)
                .then(|| ((c.strike - spot).abs(), c.strike + (cp - pp) / discount))
        })
        .collect();
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut forwards: Vec<f64> = pairs.iter().take(9).map(|(_, f)| *f).collect();
    forwards.sort_by(f64::total_cmp);
    let carry = spot / discount;
    let forward = forwards
        .get(forwards.len() / 2)
        .copied()
        // Old trades can put parity far from any real forward.
        .filter(|f| (f / carry - 1.0).abs() < 0.02 + 0.1 * years)
        .unwrap_or(carry);
    Some(GreeksInputs { forward, discount, years, spot, rate })
}

/// Fill in the Greeks, and the volatility where the feed had none. Contracts
/// that already carry Greeks (from IBKR) are left alone. Returns how many were
/// priced from a live midpoint and how many from the last trade.
fn add_greeks(i: &GreeksInputs, contracts: &mut [OptionContract]) -> (usize, usize) {
    let (mut from_mid, mut from_last) = (0, 0);
    for c in contracts.iter_mut().filter(|c| c.delta.is_none() && c.strike > 0.0) {
        let call = c.option_type == "call";
        let Some((price, mid)) = option_price(c) else { continue };
        let Some(vol) = solve_volatility(i, c.strike, call, price) else { continue };
        let sd = vol * i.years.sqrt();
        let d1 = (i.forward / c.strike).ln() / sd + 0.5 * sd;
        // Delta and gamma are against the spot price; the forward moves with it.
        let per_spot = i.discount * i.forward / i.spot;
        let delta = per_spot * if call { norm_cdf(d1) } else { norm_cdf(d1) - 1.0 };
        let gamma = per_spot * i.forward / i.spot * norm_pdf(d1) / (i.forward * sd);
        let vega = i.discount * i.forward * norm_pdf(d1) * i.years.sqrt();
        // One calendar day at an unchanged forward.
        let theta = -vega * vol / (2.0 * i.years) + i.rate * black76(i, c.strike, call, vol);
        let round = |x: f64, places: i32| (x * 10f64.powi(places)).round() / 10f64.powi(places);
        c.delta = Some(round(delta, 4));
        c.gamma = Some(round(gamma, 6));
        c.theta = Some(round(theta / 365.0, 4));
        c.vega = Some(round(vega / 100.0, 4));
        if c.implied_volatility.is_none() {
            c.implied_volatility = Some(round(vol, 4));
        }
        if mid {
            from_mid += 1;
        } else {
            from_last += 1;
        }
    }
    (from_mid, from_last)
}

#[cfg(test)]
mod greeks_tests {
    use super::*;

    fn contract(call: bool, strike: f64, mid: f64) -> OptionContract {
        OptionContract {
            contract_symbol: format!("SPXW270115{}{:08}", if call { "C" } else { "P" }, (strike * 1000.0) as u64),
            strike,
            expiry: "2027-01-15".to_string(),
            option_type: if call { "call" } else { "put" }.to_string(),
            bid: mid - 0.05,
            ask: mid + 0.05,
            last: 0.0,
            change: None,
            pct_change: None,
            volume: 0,
            open_interest: 0,
            implied_volatility: None,
            in_the_money: false,
            delta: None,
            gamma: None,
            theta: None,
            vega: None,
        }
    }

    #[test]
    fn prices_match_a_textbook_case() {
        // Hull: S=42, K=40, r=10%, vol=20%, T=0.5 gives call 4.76, put 0.81.
        let discount = (-0.05f64).exp();
        let i = GreeksInputs { forward: 42.0 / discount, discount, years: 0.5, spot: 42.0, rate: 0.10 };
        assert!((black76(&i, 40.0, true, 0.2) - 4.76).abs() < 0.005);
        assert!((black76(&i, 40.0, false, 0.2) - 0.81).abs() < 0.005);
        let vol = solve_volatility(&i, 40.0, true, black76(&i, 40.0, true, 0.2)).unwrap();
        assert!((vol - 0.2).abs() < 1e-6);
    }

    #[test]
    fn the_forward_volatility_and_greeks_come_back_from_the_prices() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-16T21:00:00Z").unwrap().with_timezone(&Utc);
        // A forward 0.5% over spot, 18% volatility, 30 days.
        let (spot, rate) = (7000.0, 0.04);
        let years = 30.0 / 365.0;
        let truth = GreeksInputs { forward: 7035.0, discount: (-rate * years as f64).exp(), years, spot, rate };
        let strikes: Vec<f64> = (0..21).map(|n| 6800.0 + 20.0 * n as f64).collect();
        let make = |call: bool| strikes.iter().map(|k| contract(call, *k, black76(&truth, *k, call, 0.18))).collect::<Vec<_>>();
        let (mut calls, mut puts) = (make(true), make(false));
        let i = greeks_inputs(&calls, &puts, spot, rate, now).unwrap();
        assert!((i.forward - 7035.0).abs() < 0.01, "{}", i.forward);
        assert_eq!(add_greeks(&i, &mut calls), (21, 0));
        add_greeks(&i, &mut puts);
        let (c, p) = (&calls[10], &puts[10]);
        assert!((c.implied_volatility.unwrap() - 0.18).abs() < 1e-3);
        // Call delta less put delta is one discounted forward per unit of spot.
        assert!((c.delta.unwrap() - p.delta.unwrap() - truth.discount * 7035.0 / 7000.0).abs() < 1e-3);
        assert!((c.gamma.unwrap() - p.gamma.unwrap()).abs() < 1e-6);
        // Against a bump of the price itself.
        let bump = |ds: f64| {
            let f = truth.forward * (spot + ds) / spot;
            black76(&GreeksInputs { forward: f, ..truth }, c.strike, true, 0.18)
        };
        assert!((c.delta.unwrap() - (bump(1.0) - bump(-1.0)) / 2.0).abs() < 1e-3);
        assert!((c.gamma.unwrap() - (bump(5.0) - 2.0 * bump(0.0) + bump(-5.0)) / 25.0).abs() < 1e-5);
        let vega = (black76(&truth, c.strike, true, 0.185) - black76(&truth, c.strike, true, 0.175)) / 1.0;
        assert!((c.vega.unwrap() - vega).abs() < 0.01);
        let later = GreeksInputs { years: years - 1.0 / 365.0, discount: (-rate * (years - 1.0 / 365.0)).exp(), ..truth };
        let day = black76(&later, c.strike, true, 0.18) - black76(&truth, c.strike, true, 0.18);
        assert!((c.theta.unwrap() - day).abs() < 0.03, "{} {day}", c.theta.unwrap());
    }

    #[test]
    fn a_price_with_no_time_value_gets_no_greeks() {
        let i = GreeksInputs { forward: 100.0, discount: 1.0, years: 0.1, spot: 100.0, rate: 0.0 };
        assert_eq!(solve_volatility(&i, 50.0, true, 50.0), None);
        assert_eq!(solve_volatility(&i, 50.0, true, 49.0), None);
    }
}

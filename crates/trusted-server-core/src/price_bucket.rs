use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PriceGranularity {
    Low,
    Medium,
    #[default]
    Dense,
    High,
    Auto,
}

/// Convert a CPM in dollars to whole cents, flooring to the cent.
///
/// Multiplying by 100 and flooring directly under-buckets common CPMs because
/// many two-decimal values are not exactly representable in binary floating
/// point: `0.29 * 100.0` is `28.999…`, which would truncate to `28` ("0.28").
/// A tiny epsilon corrects values sitting an ULP below a cent boundary without
/// promoting genuinely sub-cent values — `0.015` (`1.4999…`) still floors to
/// `1` ("0.01"), while `0.29` correctly yields `29`.
fn cpm_to_cents(cpm: f64) -> u64 {
    const CENT_EPSILON: f64 = 1e-6;
    (cpm * 100.0 + CENT_EPSILON).floor() as u64
}

#[must_use]
pub fn price_bucket(cpm: f64, granularity: PriceGranularity) -> String {
    // Reject NaN / Inf early so the cast in `cpm_to_cents` can never see a
    // non-finite value (the cast's behaviour for NaN/Inf is implementation-
    // defined in Rust and "saturate to 0" only by convention).
    if !cpm.is_finite() || cpm <= 0.0 {
        return "0.00".to_string();
    }
    match granularity {
        PriceGranularity::Low => {
            let cents = cpm_to_cents(cpm.min(5.0));
            let bucketed_cents = (cents / 50) * 50;
            format!("{:.2}", bucketed_cents as f64 / 100.0)
        }
        PriceGranularity::Medium => {
            let cents = cpm_to_cents(cpm.min(20.0));
            let bucketed_cents = (cents / 10) * 10;
            format!("{:.2}", bucketed_cents as f64 / 100.0)
        }
        PriceGranularity::High => {
            let cents = cpm_to_cents(cpm.min(20.0));
            format!("{:.2}", cents as f64 / 100.0)
        }
        PriceGranularity::Dense | PriceGranularity::Auto => dense_bucket(cpm),
    }
}

fn dense_bucket(cpm: f64) -> String {
    if cpm >= 20.0 {
        return "20.00".to_string();
    }
    if cpm >= 8.0 {
        let bucketed_cents = (cpm_to_cents(cpm) / 50) * 50;
        return format!("{:.2}", bucketed_cents as f64 / 100.0);
    }
    if cpm >= 3.0 {
        let bucketed_cents = (cpm_to_cents(cpm) / 5) * 5;
        return format!("{:.2}", bucketed_cents as f64 / 100.0);
    }
    format!("{:.2}", cpm_to_cents(cpm) as f64 / 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn price_granularity_selects_the_expected_bucket() {
        for (granularity, cpm, expected) in [
            (PriceGranularity::Dense, 0.0, "0.00"),
            (PriceGranularity::Dense, 0.01, "0.01"),
            (PriceGranularity::Dense, 0.015, "0.01"),
            (PriceGranularity::Dense, 1.23, "1.23"),
            (PriceGranularity::Dense, 2.99, "2.99"),
            (PriceGranularity::Dense, 3.00, "3.00"),
            (PriceGranularity::Dense, 3.03, "3.00"),
            (PriceGranularity::Dense, 3.05, "3.05"),
            (PriceGranularity::Dense, 7.99, "7.95"),
            (PriceGranularity::Dense, 8.00, "8.00"),
            (PriceGranularity::Dense, 8.49, "8.00"),
            (PriceGranularity::Dense, 8.50, "8.50"),
            (PriceGranularity::Dense, 19.99, "19.50"),
            (PriceGranularity::Dense, 20.00, "20.00"),
            (PriceGranularity::Dense, 50.00, "20.00"),
            (PriceGranularity::Low, 0.49, "0.00"),
            (PriceGranularity::Low, 0.50, "0.50"),
            (PriceGranularity::Low, 5.01, "5.00"),
            (PriceGranularity::Medium, 1.05, "1.00"),
            (PriceGranularity::Medium, 1.10, "1.10"),
            (PriceGranularity::Medium, 20.5, "20.00"),
            (PriceGranularity::High, 1.234, "1.23"),
            (PriceGranularity::High, 20.5, "20.00"),
            (PriceGranularity::Dense, 0.29, "0.29"),
            (PriceGranularity::Dense, 1.15, "1.15"),
            (PriceGranularity::High, 0.29, "0.29"),
            (PriceGranularity::High, 1.15, "1.15"),
            (PriceGranularity::High, 0.289, "0.28"),
        ] {
            assert_eq!(
                price_bucket(cpm, granularity),
                expected,
                "{granularity:?} at {cpm} CPM: should use the expected bucket"
            );
        }

        assert_eq!(
            price_bucket(2.53, PriceGranularity::Auto),
            price_bucket(2.53, PriceGranularity::Dense),
            "Auto: should use Dense bucketing"
        );
        for granularity in [
            PriceGranularity::Dense,
            PriceGranularity::Low,
            PriceGranularity::Medium,
            PriceGranularity::High,
            PriceGranularity::Auto,
        ] {
            for cpm in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                assert_eq!(
                    price_bucket(cpm, granularity),
                    "0.00",
                    "{granularity:?} at {cpm} CPM: should use the zero bucket"
                );
            }
        }
    }
}

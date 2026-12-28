//! Volume math shared by the serial and mixer code.

/// Trims to two decimals (0.15442 -> 0.15).
pub fn normalize_scalar(v: f32) -> f32 {
    ((f64::from(v) * 100.0).floor() / 100.0) as f32
}

/// Whether a slider moved enough to act on, given the `noise_reduction` setting.
/// Values snap to exactly 0.0 and 1.0 at the edges.
pub fn significantly_different(old: f32, new: f32, noise_reduction: &str) -> bool {
    let threshold = match noise_reduction {
        "high" => 0.035,
        "low" => 0.015,
        _ => 0.025,
    };
    f64::from((old - new).abs()) >= threshold
        || (almost_equals(new, 1.0) && old != 1.0)
        || (almost_equals(new, 0.0) && old != 0.0)
}

fn almost_equals(a: f32, b: f32) -> bool {
    f64::from((a - b).abs()) < 0.000001
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_down_to_two_decimals() {
        assert_eq!(normalize_scalar(0.15442), 0.15);
        assert_eq!(normalize_scalar(1.0), 1.0);
        assert_eq!(normalize_scalar(0.0), 0.0);
    }

    #[test]
    fn noise_thresholds_and_edges() {
        assert!(!significantly_different(0.50, 0.52, "default"));
        assert!(significantly_different(0.50, 0.53, "default"));
        assert!(significantly_different(0.50, 0.52, "low"));
        assert!(!significantly_different(0.50, 0.53, "high"));
        assert!(significantly_different(0.99, 1.0, "high"));
        assert!(significantly_different(0.01, 0.0, "high"));
        assert!(!significantly_different(1.0, 1.0, "low"));
    }
}

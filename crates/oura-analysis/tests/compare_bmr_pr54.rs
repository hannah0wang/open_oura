//! BMR before and after upstream PR #54.
//!
//! #54 rerouted `metabolic::bmr_schofield` through its blended `actinfo::bmr` port.
//! open_health's summary calls `bmr_schofield` for `total_kcal`, and the blended values
//! differ materially (see the report), so this fork keeps `bmr_schofield` on the
//! previous band formula and exposes the blend as `bmr_kcal`.
//!
//! Asserts that `bmr_schofield` and `bmr_schofield_band` both equal the previous formula
//! on every input, so a later upstream merge cannot silently reroute it again. Reports
//! how far the blended `bmr_kcal` is from it, written straight to stderr so it appears
//! in the CI log even when the test passes.

use std::io::Write;

use oura_analysis::ported::metabolic::{bmr_kcal, bmr_schofield, bmr_schofield_band};

/// `bmr_schofield` as it is on `integration` before #54 (copied verbatim).
fn previous_bmr_schofield(age_years: f64, sex: u8, weight_kg: f64) -> f64 {
    fn band(coeffs: &[(f64, f64, f64)], age: f64, kg: f64) -> f64 {
        let &(_, s, i) = coeffs
            .iter()
            .find(|&&(hi, _, _)| age < hi)
            .unwrap_or(coeffs.last().unwrap());
        s * kg + i
    }
    // (upper-age-bound, slope, intercept)
    const MALE: [(f64, f64, f64); 6] = [
        (3.0, 59.512, -30.4),
        (10.0, 22.706, 504.3),
        (18.0, 17.686, 658.2),
        (30.0, 15.057, 692.2),
        (60.0, 11.472, 873.1),
        (f64::INFINITY, 11.711, 587.7),
    ];
    const FEMALE: [(f64, f64, f64); 6] = [
        (3.0, 58.317, -31.1),
        (10.0, 20.315, 485.9),
        (18.0, 13.384, 692.6),
        (30.0, 14.818, 486.6),
        (60.0, 8.126, 845.6),
        (f64::INFINITY, 9.082, 658.5),
    ];
    match sex {
        0 => band(&MALE, age_years, weight_kg),
        1 => band(&FEMALE, age_years, weight_kg),
        _ => (band(&MALE, age_years, weight_kg) + band(&FEMALE, age_years, weight_kg)) / 2.0,
    }
}

/// #54's blended BMR, fed the way #54's `bmr_schofield` fed it: whole years (truncated),
/// whole kg (rounded).
fn blended(age_years: f64, sex: u8, weight_kg: f64) -> f64 {
    f64::from(bmr_kcal(age_years.max(0.0) as u32, weight_kg.max(0.0).round() as u32, sex))
}

/// What the blended function would return if it were the previous formula with only
/// #54's rounding applied: whole years (truncated), whole kg, whole kcal (half up).
fn previous_with_new_rounding(age_years: f64, sex: u8, weight_kg: f64) -> f64 {
    let age = age_years.max(0.0).trunc();
    let kg = weight_kg.max(0.0).round();
    (previous_bmr_schofield(age, sex, kg) + 0.5).floor()
}

#[derive(Default)]
struct Stats {
    n: u32,
    sum_abs: f64,
    sum_signed: f64,
    max_abs: f64,
    worst: (f64, f64, f64, f64), // age, kg, previous, new
    over_5: u32,
    over_20: u32,
    unexplained_max: f64,
    unexplained_n: u32,
}

impl Stats {
    fn add(&mut self, age: f64, kg: f64, previous: f64, new: f64, unexplained: f64) {
        let d = new - previous;
        self.n += 1;
        self.sum_abs += d.abs();
        self.sum_signed += d;
        if d.abs() > self.max_abs {
            self.max_abs = d.abs();
            self.worst = (age, kg, previous, new);
        }
        self.over_5 += u32::from(d.abs() > 5.0);
        self.over_20 += u32::from(d.abs() > 20.0);
        if unexplained.abs() > 1e-9 {
            self.unexplained_n += 1;
            self.unexplained_max = self.unexplained_max.max(unexplained.abs());
        }
    }
}

const BANDS: [(&str, f64, f64); 6] = [
    ("0-3", 0.0, 3.0),
    ("3-10", 3.0, 10.0),
    ("10-18", 10.0, 18.0),
    ("18-30", 18.0, 30.0),
    ("30-60", 30.0, 60.0),
    ("60+", 60.0, f64::INFINITY),
];

#[test]
fn bmr_schofield_keeps_the_band_formula_and_blend_is_reported() {
    let mut ages: Vec<f64> = (1..=100).map(f64::from).collect();
    ages.extend([2.5, 17.5, 29.9, 45.7, 59.99, 64.3]);
    let weights: Vec<f64> = (6..=300).map(|w| f64::from(w) * 0.5).collect(); // 3.0 ..= 150.0 kg

    let mut report = String::new();
    let mut line = |s: String| {
        report.push_str(&s);
        report.push('\n');
    };
    line("==== bmr_schofield before vs after PR #54 (kcal/day) ====".into());
    line("(\"new\" = #54's blended bmr_kcal; bmr_schofield itself is asserted unchanged)".into());
    line(format!(
        "grid: {} ages x {} weights (3.0-150.0 kg by 0.5) x sex 0/1/2",
        ages.len(),
        weights.len()
    ));

    let mut band_identical = true;
    let mut schofield_unchanged = true;
    for sex in 0..=2u8 {
        let label = ["male (0)", "female (1)", "other/unknown (2, averaged)"][sex as usize];
        let mut all = Stats::default();
        let mut by_band: Vec<Stats> = (0..BANDS.len()).map(|_| Stats::default()).collect();
        for &age in &ages {
            for &kg in &weights {
                let previous = previous_bmr_schofield(age, sex, kg);
                let new = blended(age, sex, kg);
                if bmr_schofield(age, sex, kg) != previous {
                    schofield_unchanged = false;
                }
                let unexplained = new - previous_with_new_rounding(age, sex, kg);
                if bmr_schofield_band(age, sex, kg) != previous {
                    band_identical = false;
                }
                all.add(age, kg, previous, new, unexplained);
                let b = BANDS.iter().position(|&(_, lo, hi)| age >= lo && age < hi).unwrap();
                by_band[b].add(age, kg, previous, new, unexplained);
            }
        }
        line(String::new());
        line(format!("-- {label}: {} inputs", all.n));
        line(format!(
            "   mean |diff| {:.2}, mean signed diff {:+.2}, max |diff| {:.2} at age {} / {} kg ({:.2} -> {:.0})",
            all.sum_abs / f64::from(all.n),
            all.sum_signed / f64::from(all.n),
            all.max_abs,
            all.worst.0,
            all.worst.1,
            all.worst.2,
            all.worst.3,
        ));
        line(format!(
            "   |diff| > 5 kcal: {} inputs, > 20 kcal: {} inputs",
            all.over_5, all.over_20
        ));
        line(format!(
            "   not explained by rounding: {} inputs (max {:.2} kcal)",
            all.unexplained_n, all.unexplained_max
        ));
        line("   by age band: band | mean |diff| | max |diff| | unexplained inputs".into());
        for (i, s) in by_band.iter().enumerate() {
            if s.n == 0 {
                continue;
            }
            line(format!(
                "   {:>6} | {:>6.2} | {:>6.2} | {}",
                BANDS[i].0,
                s.sum_abs / f64::from(s.n),
                s.max_abs,
                s.unexplained_n
            ));
        }
    }

    line(String::new());
    line("-- typical adults (age, kg, sex): previous -> new".into());
    for (age, kg, sex) in [
        (25.0, 60.0, 1u8),
        (25.0, 80.0, 0),
        (34.6, 68.3, 1),
        (42.0, 80.4, 0),
        (42.0, 80.6, 0),
        (55.0, 72.0, 2),
        (70.0, 65.0, 1),
    ] {
        line(format!(
            "   {age:>5} {kg:>6} {sex}: {:>8.2} -> {:>5.0} ({:+.2})",
            previous_bmr_schofield(age, sex, kg),
            blended(age, sex, kg),
            blended(age, sex, kg) - previous_bmr_schofield(age, sex, kg)
        ));
    }
    line(format!(
        "\nbmr_schofield_band identical to the previous formula on every input: {band_identical}"
    ));
    line(format!(
        "bmr_schofield identical to the previous formula on every input: {schofield_unchanged}"
    ));
    line("==== end of report ====".into());

    // Straight to the stderr handle: the test harness captures print macros, not this.
    let _ = std::io::stderr().write_all(report.as_bytes());

    assert!(
        band_identical,
        "bmr_schofield_band should be the previous formula unchanged"
    );
    assert!(
        schofield_unchanged,
        "bmr_schofield must stay on the previous band formula (open_health's total_kcal)"
    );
}

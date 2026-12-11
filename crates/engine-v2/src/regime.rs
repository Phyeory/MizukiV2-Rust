//! Topological regime derivation (strategyV2.md §4): the regime is a pure
//! function of the posterior phase vector against derived noise floors
//! μ* = σ_t/√τ and φ* = σ_φ/√α — no fixed thresholds.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Regime {
    #[default]
    Idle,
    Consolidation,
    Trend,
    Continuation,
    Exhaustion,
    Transition,
    Reversal,
}

impl Regime {
    pub const ALL: [Regime; 7] = [
        Regime::Idle,
        Regime::Consolidation,
        Regime::Trend,
        Regime::Continuation,
        Regime::Exhaustion,
        Regime::Transition,
        Regime::Reversal,
    ];

    pub fn code(self) -> usize {
        self as usize
    }

    pub fn from_code(code: usize) -> Regime {
        Regime::ALL.get(code).copied().unwrap_or_default()
    }

    /// Projection onto the pipeline-facing regime vocabulary.
    pub fn public(self) -> domain::Regime {
        match self {
            Regime::Idle | Regime::Consolidation => domain::Regime::Idle,
            Regime::Trend => domain::Regime::Trend,
            Regime::Continuation => domain::Regime::Continuation,
            Regime::Exhaustion | Regime::Transition => domain::Regime::Exhaustion,
            Regime::Reversal => domain::Regime::Reversal,
        }
    }
}

pub fn derive_regime(
    mu: f64,
    mu_dot: f64,
    phi: f64,
    sigma_t: f64,
    sigma_phi: f64,
    alpha: f64,
    tau: f64,
) -> Regime {
    let mut mu_star = sigma_t / tau.max(1e-9).sqrt();
    let mut phi_star = sigma_phi / alpha.max(1e-9).sqrt();
    if !mu_star.is_finite() {
        mu_star = 0.0;
    }
    if !phi_star.is_finite() {
        phi_star = 0.0;
    }
    let abs_mu = mu.abs();
    let abs_phi = phi.abs();
    if abs_mu <= mu_star && abs_phi <= phi_star {
        return Regime::Idle;
    }
    if abs_mu <= mu_star && abs_phi > phi_star {
        return Regime::Consolidation;
    }
    let aligned = (mu > 0.0 && mu_dot >= 0.0) || (mu < 0.0 && mu_dot <= 0.0);
    if abs_mu > mu_star && aligned {
        let flow_with = (mu > 0.0 && phi > 0.0) || (mu < 0.0 && phi < 0.0);
        return if flow_with { Regime::Trend } else { Regime::Transition };
    }
    let decelerating = (mu > 0.0 && mu_dot < 0.0) || (mu < 0.0 && mu_dot > 0.0);
    if abs_mu > mu_star && decelerating {
        let against = (mu > 0.0 && phi < -phi_star) || (mu < 0.0 && phi > phi_star);
        return if against { Regime::Reversal } else { Regime::Exhaustion };
    }
    Regime::Continuation
}

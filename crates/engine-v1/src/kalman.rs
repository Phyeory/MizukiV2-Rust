//! Two-state (price, momentum) Kalman filter with an auto-tuned
//! measurement variance from the last 10 prices.

use std::collections::VecDeque;

use domain::numeric::py_sum;

#[derive(Debug, Clone)]
pub struct KalmanMomentum {
    decay: f64,
    q_price: f64,
    q_momentum: f64,
    r: f64,
    p: f64,
    m: f64,
    p00: f64,
    p01: f64,
    p11: f64,
    buf: VecDeque<f64>,
    initialised: bool,
}

const VAR_WINDOW: usize = 10;

impl KalmanMomentum {
    pub fn new(gamma: f64) -> Self {
        KalmanMomentum {
            decay: 1.0 - gamma,
            q_price: 0.01,
            q_momentum: 0.05,
            r: 1.0,
            p: 0.0,
            m: 0.0,
            p00: 1.0,
            p01: 0.0,
            p11: 1.0,
            buf: VecDeque::with_capacity(VAR_WINDOW + 1),
            initialised: false,
        }
    }

    fn auto_r(&mut self, price: f64) {
        self.buf.push_back(price);
        if self.buf.len() > VAR_WINDOW {
            self.buf.pop_front();
        }
        let n = self.buf.len();
        if n >= 3 {
            let mean = py_sum(self.buf.iter().copied()) / n as f64;
            let var = py_sum(self.buf.iter().map(|x| (x - mean) * (x - mean))) / n as f64;
            if var > 0.0 {
                self.r = var;
            }
        }
    }

    /// Returns the filtered (price, momentum).
    pub fn update(&mut self, price: f64) -> (f64, f64) {
        self.auto_r(price);
        if !self.initialised {
            self.p = price;
            self.m = 0.0;
            self.p00 = 1.0;
            self.p01 = 0.0;
            self.p11 = 1.0;
            self.initialised = true;
            return (self.p, self.m);
        }
        let d = self.decay;
        let p_pred = self.p + self.m;
        let m_pred = d * self.m;
        let fp00 = self.p00 + self.p01;
        let fp01 = self.p01 + self.p11;
        let fp10 = d * self.p01;
        let fp11 = d * self.p11;
        let pp00 = fp00 + fp01 + self.q_price;
        let pp01 = fp01 * d;
        let pp11 = fp11 * d + self.q_momentum;
        let y = price - p_pred;
        let s_inv = 1.0 / (pp00 + self.r);
        let pp10 = fp10 + fp11;
        let k0 = pp00 * s_inv;
        let k1 = pp10 * s_inv;
        self.p = p_pred + k0 * y;
        self.m = m_pred + k1 * y;
        self.p00 = (1.0 - k0) * pp00;
        self.p01 = (1.0 - k0) * pp01;
        self.p11 = -k1 * pp01 + pp11;
        (self.p, self.m)
    }
}

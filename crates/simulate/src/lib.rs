//! Simulated execution.  `ForwardTester` fills engine signals; `replay`
//! drives a whole candle tape through the one 4-state expansion and
//! force-closes at tape end (`recording_ended`).

mod tester;

pub use tester::{Action, Costs, ExecMode, ForwardTester, Outcome, SimTrade, Stats, intrabar_price};

use domain::{Candle, Engine};

/// Reason booked when a position is still open at tape end.
pub const RECORDING_ENDED: &str = "recording_ended";

/// Replay `candles` through `engine` and return the finished tester.
pub fn replay(engine: Box<dyn Engine>, costs: Costs, candles: &[Candle]) -> ForwardTester {
    let mut ft = ForwardTester::new(engine, costs);
    for c in candles {
        for s in c.states() {
            ft.update(&s);
        }
    }
    ft.finish(RECORDING_ENDED);
    ft
}

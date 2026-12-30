//! The grid's own position and PnL, from fills on orders the grid placed and nothing else.

use crate::plan::GridSide;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Ledger {
    sign: f64,
    contract_size: f64,
    /// Open size in order units, never negative.
    pub(crate) size: f64,
    pub(crate) average: f64,
    /// Before fees.
    pub(crate) realised: f64,
    pub(crate) fees: f64,
}

impl Ledger {
    pub(crate) fn new(side: GridSide, contract_size: f64) -> Self {
        Self {
            sign: match side {
                GridSide::Long => 1.0,
                GridSide::Short => -1.0,
            },
            contract_size,
            size: 0.0,
            average: 0.0,
            realised: 0.0,
            fees: 0.0,
        }
    }

    /// As it was saved. The sign and contract size come from the grid.
    pub(crate) fn restored(mut self, size: f64, average: f64, realised: f64, fees: f64) -> Self {
        (self.size, self.average) = (size, average);
        (self.realised, self.fees) = (realised, fees);
        self
    }

    pub(crate) fn open(&mut self, price: f64, amount: f64, fee_rate: f64) {
        let size = self.size + amount;
        self.average = (self.average * self.size + price * amount) / size;
        self.size = size;
        self.fees += price * amount * self.contract_size * fee_rate;
    }

    /// A reduce-only order cannot close more than is open.
    pub(crate) fn close(&mut self, price: f64, amount: f64, fee_rate: f64) {
        let closed = amount.min(self.size);
        self.realised += (price - self.average) * closed * self.sign * self.contract_size;
        self.size -= closed;
        self.fees += price * amount * self.contract_size * fee_rate;
    }

    pub(crate) fn unrealised(&self, mark: f64) -> f64 {
        if self.size == 0.0 {
            return 0.0;
        }
        (mark - self.average) * self.size * self.sign * self.contract_size
    }

    /// Realised less fees, plus the open part at mark. Funding is left out.
    pub(crate) fn total(&self, mark: f64) -> f64 {
        self.realised - self.fees + self.unrealised(mark)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_round_trip_books_its_profit_less_both_fees() {
        for (side, close) in [(GridSide::Long, 110.0), (GridSide::Short, 90.0)] {
            let mut ledger = Ledger::new(side, 1.0);
            ledger.open(100.0, 1.0, 0.001);
            ledger.open(100.0, 1.0, 0.001);
            assert_eq!(ledger.unrealised(close), 20.0);
            ledger.close(close, 1.0, 0.0);
            assert_eq!((ledger.size, ledger.realised), (1.0, 10.0));
            assert!((ledger.total(100.0) - 9.8).abs() < 1e-9);
        }
    }
}

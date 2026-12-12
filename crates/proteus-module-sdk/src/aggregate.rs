//! Public worker contract for the standalone aggregate program. A component
//! may implement this family with [crate::run_unary_family].
use crate::protocol::{UnaryProcessContract, UnaryProcessFamily};

pub use crate::contracts::{aggregate_lab::AggregateBatch, record_store::AggregateResult};

pub struct Aggregate;

impl UnaryProcessFamily for Aggregate {
    type Request = AggregateBatch;
    type Response = AggregateResult;

    const CONTRACT: &'static UnaryProcessContract =
        &UnaryProcessContract::new("aggregate", "v1", &["aggregate.calculate"]);
}

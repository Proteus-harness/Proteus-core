//! A standalone aggregate/v1 process. Build without the SDK host feature.
use anyhow::{Result, ensure};
use proteus_module_sdk::{
    aggregate::{Aggregate, AggregateBatch, AggregateResult},
    run_unary_family,
};

fn calculate(batch: AggregateBatch) -> Result<AggregateResult> {
    batch.validate()?;
    let mut values = batch.values;
    values.sort_unstable();
    Ok(AggregateResult {
        count: values.len() as u32,
        sum: values.iter().map(|value| i64::from(*value)).sum(),
        min: values[0],
        max: values[values.len() - 1],
    })
}

fn main() -> Result<()> {
    run_unary_family::<Aggregate, _>(|binding| {
        ensure!(
            binding.module_id == "numbers",
            "expected the numbers export"
        );
        ensure!(
            binding
                .module_config
                .as_object()
                .is_some_and(|settings| settings.is_empty()),
            "this implementation has no settings"
        );
        Ok(calculate)
    })
}

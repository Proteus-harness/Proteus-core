//! Scoped selection validation probe. Not a model, process, storage or UI benchmark.
use anyhow::{Result, ensure};
use proteus_contracts::{
    contracts::ToolSelectionOutput,
    domain::{ToolSafety, ToolSpec},
};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    hint::black_box,
    time::Instant,
};

type Validate = fn(&ToolSelectionOutput, &[ToolSpec]) -> Result<()>;

fn sorted_index(output: &ToolSelectionOutput, candidates: &[ToolSpec]) -> Result<()> {
    let mut index: Vec<_> = candidates.iter().collect();
    index.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    let mut names = HashSet::new();
    for tool in &output.tools {
        ensure!(
            names.insert(&tool.name),
            "duplicate selected tool: {}",
            tool.name
        );
        let start = index.partition_point(|candidate| candidate.name < tool.name);
        ensure!(
            index[start..]
                .iter()
                .take_while(|candidate| candidate.name == tool.name)
                .any(|candidate| *candidate == tool),
            "tool selection changed or invented registered tool '{}'",
            tool.name
        );
    }
    Ok(())
}

enum Candidates<'a> {
    One(&'a ToolSpec),
    Several(Vec<&'a ToolSpec>),
}
impl<'a> Candidates<'a> {
    fn add(&mut self, candidate: &'a ToolSpec) {
        match self {
            Self::One(first) => *self = Self::Several(vec![*first, candidate]),
            Self::Several(candidates) => candidates.push(candidate),
        }
    }
    fn accepts(&self, tool: &ToolSpec) -> bool {
        match self {
            Self::One(candidate) => *candidate == tool,
            Self::Several(candidates) => candidates.iter().any(|candidate| *candidate == tool),
        }
    }
}

fn hash_index(output: &ToolSelectionOutput, candidates: &[ToolSpec]) -> Result<()> {
    let mut index = HashMap::<&str, Candidates<'_>>::with_capacity(candidates.len());
    for candidate in candidates {
        match index.entry(&candidate.name) {
            Entry::Vacant(entry) => {
                entry.insert(Candidates::One(candidate));
            }
            Entry::Occupied(mut entry) => entry.get_mut().add(candidate),
        }
    }
    let mut names = HashSet::new();
    for tool in &output.tools {
        ensure!(
            names.insert(&tool.name),
            "duplicate selected tool: {}",
            tool.name
        );
        ensure!(
            index
                .get(tool.name.as_str())
                .is_some_and(|group| group.accepts(tool)),
            "tool selection changed or invented registered tool '{}'",
            tool.name
        );
    }
    Ok(())
}

fn spec(index: usize) -> ToolSpec {
    ToolSpec::new(
        format!("tool_{index:05}"),
        "Selection validation probe",
        json!({
            "type": "object", "properties": {"path": {"type": "string"}, "limit": {"type": "integer", "minimum": 1}},
            "required": ["path"], "additionalProperties": false
        }),
        ToolSafety::ReadOnly,
    )
}

fn shuffled(mut candidates: Vec<ToolSpec>) -> Vec<ToolSpec> {
    let mut seed = 0x9e3779b97f4a7c15_u64;
    for index in (1..candidates.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        candidates.swap(index, seed as usize % (index + 1));
    }
    candidates
}

fn controls(algorithms: &[(&str, Validate)]) {
    let originals: Vec<_> = (0..64).map(spec).collect();
    let mut candidates = originals.clone();
    for original in &originals {
        let mut changed = original.clone();
        changed.description = "same name, different spec".into();
        candidates.push(changed);
    }
    let candidates = shuffled(candidates);
    for (_, validate) in algorithms {
        validate(&ToolSelectionOutput::new(originals.clone()), &candidates).unwrap();
        let mut duplicate = originals.clone();
        duplicate.push(originals[0].clone());
        assert_eq!(
            validate(&ToolSelectionOutput::new(duplicate), &candidates)
                .unwrap_err()
                .to_string(),
            "duplicate selected tool: tool_00000"
        );
        let mut changed_first = originals.clone();
        changed_first[0].metadata = json!({"changed": true});
        changed_first.push(originals[0].clone());
        assert_eq!(
            validate(&ToolSelectionOutput::new(changed_first), &candidates)
                .unwrap_err()
                .to_string(),
            "tool selection changed or invented registered tool 'tool_00000'"
        );
        validate(&ToolSelectionOutput::new(vec![]), &[]).unwrap();
    }
}

fn main() {
    let selected =
        std::env::var("PROTEUS_SELECTION_ALGORITHMS").unwrap_or_else(|_| "api,vec,map".into());
    let algorithms: Vec<(&str, Validate)> = [
        ("api", ToolSelectionOutput::validate_against as Validate),
        ("vec", sorted_index as Validate),
        ("map", hash_index as Validate),
    ]
    .into_iter()
    .filter(|(name, _)| selected.split(',').any(|selected| selected == *name))
    .collect();
    assert!(!algorithms.is_empty());
    controls(&algorithms);
    let samples = std::env::var("PROTEUS_SELECTION_SAMPLES")
        .map_or(5, |value| value.parse::<usize>().unwrap());
    assert!((1..=50).contains(&samples));
    for size in [1, 16, 64, 256, 1024] {
        let originals: Vec<_> = (0..size).map(spec).collect();
        for order in ["sorted", "shuffled"] {
            let candidates = if order == "sorted" {
                originals.clone()
            } else {
                shuffled(originals.clone())
            };
            for selection in ["all", "subset"] {
                let tools = if selection == "all" || size == 1 {
                    originals.clone()
                } else {
                    vec![originals[0].clone(), originals[size - 1].clone()]
                };
                let output = ToolSelectionOutput::new(tools);
                let iterations = if selection == "subset" {
                    20_000
                } else {
                    match size {
                        1 => 50_000,
                        16 => 10_000,
                        64 => 2_000,
                        256 => 250,
                        _ => 40,
                    }
                };
                for sample in 0..samples {
                    // Rotate algorithms to avoid always timing the same one cold.
                    for offset in 0..algorithms.len() {
                        let (algorithm, validate) =
                            algorithms[(sample + offset) % algorithms.len()];
                        for _ in 0..8 {
                            validate(black_box(&output), black_box(&candidates)).unwrap();
                        }
                        let start = Instant::now();
                        for _ in 0..iterations {
                            validate(black_box(&output), black_box(&candidates)).unwrap();
                        }
                        let nanoseconds = start.elapsed().as_nanos();
                        println!(
                            "SELECTION_VALIDATION_BENCH {}",
                            json!({
                                "algorithm": algorithm, "candidates": size, "selected": output.tools.len(),
                                "selection": selection, "order": order, "sample": sample,
                                "iterations": iterations, "nanoseconds": nanoseconds,
                                "results_exact": true, "duplicate_controls_exact": true,
                                "boundary": "ToolSelectionOutput::validate_against or named prototype; no model/process/storage/UI"
                            })
                        );
                    }
                }
            }
        }
    }
}

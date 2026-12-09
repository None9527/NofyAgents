#![cfg(all(feature = "sqlite", feature = "workflow"))]
//! 4-dimensional 64-case deterministic cross-matrix test suite built on `SimClock`
//! and `FaultInjectingCheckpointer`. Zero OS sandbox dependencies; runs in milliseconds.

#[path = "deterministic_matrix/harness.rs"]
mod harness;

#[path = "deterministic_matrix/dim1_faults.rs"]
mod dim1_faults;

#[path = "deterministic_matrix/dim2_generations.rs"]
mod dim2_generations;

#[path = "deterministic_matrix/dim3_multiturn.rs"]
mod dim3_multiturn;

#[path = "deterministic_matrix/dim4_childwork.rs"]
mod dim4_childwork;

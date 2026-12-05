//! GoNuts panel server library.
//!
//! The task-1 binary only serves `/healthz`; this library hosts the focused
//! modules the later migration tasks build on. Task 2 contributes the
//! configuration contract and the crypto/identifier primitives ported from
//! `panel/internal/config` and `panel/internal/auth`.

pub mod auth;
pub mod config;
pub mod crypto;
pub mod error;
pub mod limiter;
pub mod model;
pub mod postgres;
pub mod pricing;
pub mod protocol;
pub mod ranking;
pub mod relay;
pub mod store;
pub mod swarm;
pub mod web;

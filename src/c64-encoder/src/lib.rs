pub mod build_report;
pub mod builder;
pub mod charmap;
pub mod command;
pub mod encoder;
pub mod evaluator;
pub mod intro;
pub mod render_resource;
pub mod sequence;

/// Default sector interleave shared by the disk planner and regular loader.
///
/// Selected by VICE true-drive timing over all coprime strides for the
/// 20-sector tracks, and shared at build time so a custom planner interleave
/// cannot drift from the runtime sector mapping. Must stay coprime with every
/// usable-sector modulus (`20`, `18`, `17`, and `16`).
pub const DEFAULT_INTERLEAVE: u8 = 11;

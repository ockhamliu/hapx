// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

// The one counting global allocator registration in the product.
//
// The runtime memory-statistics contract's counted-heap readings need a global
// allocator that keeps a live-byte count, and a registration may only live in
// the final binary: registered in a library it would silently apply to every
// binary in the crate graph, and `arkts-lsp`'s production sources may not carry
// the `unsafe` a `GlobalAlloc` implementation needs. The accounting itself is
// production code (`arkts_lsp::metrics::alloc`); this line installs it.
//
// It is compile-time and never replaced at runtime. Every allocation in this
// process, including the Rust runtime's own before `main`, goes through it, so
// the counted readings have a process-start baseline and no enable-time window.
#[global_allocator]
static HAPX_ALLOCATOR: hapx::alloc::CountingAllocator = hapx::alloc::CountingAllocator;

fn main() {
    hapx::main_entry();
}

#![no_main]
use std::sync::LazyLock;

use stvtf::fuzzing::{BaseDemo, base_demo};

static BASE: LazyLock<BaseDemo> = LazyLock::new(|| base_demo(include_bytes!("../../tests/fixtures/tc_hydro.dem")));

libfuzzer_sys::fuzz_target!(|data: &[u8]| stvtf::fuzzing::handover(&BASE, data));

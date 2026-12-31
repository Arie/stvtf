//! Writes starting inputs from the fixtures, from the repository's root:
//! `RUSTFLAGS='--cfg fuzzing' cargo +nightly run --manifest-path fuzz/Cargo.toml --bin seed`

fn main() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
    let bytes = std::fs::read(format!("{root}/tests/fixtures/bots_cp_badlands.cap")).unwrap();
    let (channel, decoder) = stvtf::fuzzing::seeds(&bytes);
    // An STV demo and a player's own: the second has console and user commands.
    let demo = ["tc_hydro.dem", "pov_koth_viaduct.dem"]
        .iter()
        .flat_map(|name| stvtf::fuzzing::demo_seeds(&std::fs::read(format!("{root}/tests/fixtures/{name}")).unwrap()))
        .collect();
    // The start of a demo, for the targets that play one.
    let base = stvtf::fuzzing::base_demo(&std::fs::read(format!("{root}/tests/fixtures/tc_hydro.dem")).unwrap());
    let (index, handover) = (stvtf::fuzzing::index_seeds(&base), stvtf::fuzzing::handover_seeds(&base));
    for (target, inputs) in [
        ("relay_hub", channel.clone()),
        ("channel", channel),
        ("decoder", decoder),
        ("demo", demo),
        ("index", index),
        ("handover", handover),
    ] {
        let dir = format!("{root}/fuzz/corpus/{target}");
        std::fs::create_dir_all(&dir).unwrap();
        for (n, input) in inputs.iter().enumerate() {
            std::fs::write(format!("{dir}/seed_{n}"), input).unwrap();
        }
    }
}

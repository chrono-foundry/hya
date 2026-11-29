//! The member handles `hya/multi-agent` mints under `HYA_HANDLE_SEED`, so a
//! script can name members before the backend starts.

/// The operator names the bundle draws from.
const NAMES: &str =
    include_str!("../../../../bundles/builtin/multi-agent/native/core/src/handle_names.txt");

/// Leaves the bundle mints for a seeded backend, in spawn order: each is
/// `<prefix>-<operator>` from its next SplitMix64 draw over the operator
/// names, assuming no earlier leaf of the team collides.
pub struct SeededHandles {
    state: u64,
}

impl SeededHandles {
    /// The draws of a backend started with `HYA_HANDLE_SEED=seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// The next member's leaf for `prefix`.
    pub fn next(&mut self, prefix: &str) -> String {
        let names: Vec<&str> = NAMES
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let index = (u128::from(z) * names.len() as u128) >> 64;
        format!("{prefix}-{}", names[index as usize])
    }
}

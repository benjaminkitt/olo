#[path = "../../../crates/armada-proto/tests/scratch/mod.rs"]
mod scratch;
pub(crate) use scratch::TestDir;

impl TestDir {
    pub(crate) fn new(kind: &str) -> Self {
        // The longest runtime path is the private runtime in pool_place.
        Self::within(kind, 81 - "/rt-own/olo-armada".len())
    }

    pub(crate) fn within(kind: &str, limit: usize) -> Self {
        // (Tests give the daemon paths under it as text: a folder whose path isn't UTF-8 is
        // passed over, as the tests' usual one is.)
        let asked = std::env::var_os("OLO_ARMADAD_TEST_TMPDIR").filter(|dir| !dir.is_empty()).filter(|dir| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::canonicalize(dir).unwrap().to_str().is_some()
        });
        Self::make("", &format!("oa-{kind}-"), limit, asked)
    }
}

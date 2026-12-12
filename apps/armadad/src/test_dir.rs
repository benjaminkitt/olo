#[path = "../../../crates/armada-proto/tests/scratch/mod.rs"]
mod scratch;
pub(crate) use scratch::TestDir;

impl TestDir {
    pub(crate) fn new(kind: &str) -> Self {
        // The longest runtime path is the private runtime in pool_place.
        Self::within(kind, 81 - "/rt-own/olo-armada".len())
    }

    pub(crate) fn within(kind: &str, limit: usize) -> Self {
        Self::make("", &format!("oa-{kind}-"), limit, std::env::var_os("OLO_ARMADAD_TEST_TMPDIR"))
    }
}

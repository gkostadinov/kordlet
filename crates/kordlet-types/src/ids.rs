//! Ids shaped `<prefix>-<32 lower hex>` that sort by creation time.

use crate::clock::Entropy;
use crate::time::TsUs;

/// Makes an id whose leading bytes are the creation time, so ids sort by creation.
#[allow(unused)]
pub fn new_id(prefix: &str, now: TsUs, entropy: &mut dyn Entropy) -> String {
    todo!()
}

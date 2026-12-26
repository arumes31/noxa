//! Immutable, identity-stable profile portraits. Uploaded avatars take
//! precedence; callers must authorize the lookup first.

use sha2::{Digest, Sha256};

/// `COUNT` and the numbered portraits form the v1 assignment contract. Do
/// not reorder or expand this pool: doing so would change existing users'
/// pictures.
pub const COUNT: usize = 100;

/// Copies of internal/defaultavatars/portraits; rust/tools/golden.sh fails
/// when the two folders differ.
static PORTRAITS: [&[u8]; COUNT] = [
    include_bytes!("../portraits/001.webp"),
    include_bytes!("../portraits/002.webp"),
    include_bytes!("../portraits/003.webp"),
    include_bytes!("../portraits/004.webp"),
    include_bytes!("../portraits/005.webp"),
    include_bytes!("../portraits/006.webp"),
    include_bytes!("../portraits/007.webp"),
    include_bytes!("../portraits/008.webp"),
    include_bytes!("../portraits/009.webp"),
    include_bytes!("../portraits/010.webp"),
    include_bytes!("../portraits/011.webp"),
    include_bytes!("../portraits/012.webp"),
    include_bytes!("../portraits/013.webp"),
    include_bytes!("../portraits/014.webp"),
    include_bytes!("../portraits/015.webp"),
    include_bytes!("../portraits/016.webp"),
    include_bytes!("../portraits/017.webp"),
    include_bytes!("../portraits/018.webp"),
    include_bytes!("../portraits/019.webp"),
    include_bytes!("../portraits/020.webp"),
    include_bytes!("../portraits/021.webp"),
    include_bytes!("../portraits/022.webp"),
    include_bytes!("../portraits/023.webp"),
    include_bytes!("../portraits/024.webp"),
    include_bytes!("../portraits/025.webp"),
    include_bytes!("../portraits/026.webp"),
    include_bytes!("../portraits/027.webp"),
    include_bytes!("../portraits/028.webp"),
    include_bytes!("../portraits/029.webp"),
    include_bytes!("../portraits/030.webp"),
    include_bytes!("../portraits/031.webp"),
    include_bytes!("../portraits/032.webp"),
    include_bytes!("../portraits/033.webp"),
    include_bytes!("../portraits/034.webp"),
    include_bytes!("../portraits/035.webp"),
    include_bytes!("../portraits/036.webp"),
    include_bytes!("../portraits/037.webp"),
    include_bytes!("../portraits/038.webp"),
    include_bytes!("../portraits/039.webp"),
    include_bytes!("../portraits/040.webp"),
    include_bytes!("../portraits/041.webp"),
    include_bytes!("../portraits/042.webp"),
    include_bytes!("../portraits/043.webp"),
    include_bytes!("../portraits/044.webp"),
    include_bytes!("../portraits/045.webp"),
    include_bytes!("../portraits/046.webp"),
    include_bytes!("../portraits/047.webp"),
    include_bytes!("../portraits/048.webp"),
    include_bytes!("../portraits/049.webp"),
    include_bytes!("../portraits/050.webp"),
    include_bytes!("../portraits/051.webp"),
    include_bytes!("../portraits/052.webp"),
    include_bytes!("../portraits/053.webp"),
    include_bytes!("../portraits/054.webp"),
    include_bytes!("../portraits/055.webp"),
    include_bytes!("../portraits/056.webp"),
    include_bytes!("../portraits/057.webp"),
    include_bytes!("../portraits/058.webp"),
    include_bytes!("../portraits/059.webp"),
    include_bytes!("../portraits/060.webp"),
    include_bytes!("../portraits/061.webp"),
    include_bytes!("../portraits/062.webp"),
    include_bytes!("../portraits/063.webp"),
    include_bytes!("../portraits/064.webp"),
    include_bytes!("../portraits/065.webp"),
    include_bytes!("../portraits/066.webp"),
    include_bytes!("../portraits/067.webp"),
    include_bytes!("../portraits/068.webp"),
    include_bytes!("../portraits/069.webp"),
    include_bytes!("../portraits/070.webp"),
    include_bytes!("../portraits/071.webp"),
    include_bytes!("../portraits/072.webp"),
    include_bytes!("../portraits/073.webp"),
    include_bytes!("../portraits/074.webp"),
    include_bytes!("../portraits/075.webp"),
    include_bytes!("../portraits/076.webp"),
    include_bytes!("../portraits/077.webp"),
    include_bytes!("../portraits/078.webp"),
    include_bytes!("../portraits/079.webp"),
    include_bytes!("../portraits/080.webp"),
    include_bytes!("../portraits/081.webp"),
    include_bytes!("../portraits/082.webp"),
    include_bytes!("../portraits/083.webp"),
    include_bytes!("../portraits/084.webp"),
    include_bytes!("../portraits/085.webp"),
    include_bytes!("../portraits/086.webp"),
    include_bytes!("../portraits/087.webp"),
    include_bytes!("../portraits/088.webp"),
    include_bytes!("../portraits/089.webp"),
    include_bytes!("../portraits/090.webp"),
    include_bytes!("../portraits/091.webp"),
    include_bytes!("../portraits/092.webp"),
    include_bytes!("../portraits/093.webp"),
    include_bytes!("../portraits/094.webp"),
    include_bytes!("../portraits/095.webp"),
    include_bytes!("../portraits/096.webp"),
    include_bytes!("../portraits/097.webp"),
    include_bytes!("../portraits/098.webp"),
    include_bytes!("../portraits/099.webp"),
    include_bytes!("../portraits/100.webp"),
];

/// Returns a local 256px WebP selected by account identity, never nickname
/// or device/session ID; `None` for the empty identity. It does not persist
/// a profile or infer a user's gender.
pub fn get(unique_id: impl AsRef<[u8]>) -> Option<&'static [u8]> {
    let unique_id = unique_id.as_ref();
    if unique_id.is_empty() {
        return None;
    }
    let hash = Sha256::digest(unique_id);
    let number = u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]);
    Some(PORTRAITS[number as usize % COUNT])
}

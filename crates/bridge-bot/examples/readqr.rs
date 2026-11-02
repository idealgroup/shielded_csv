//! Reads the QR code out of each picture given: `cargo run -p glass-bridge-bot
//! --example readqr -- card.png …`. What the bridge sees in a forwarded card.
fn main() {
    for path in std::env::args().skip(1) {
        let img = match image::open(&path) {
            Ok(img) => img.to_luma8(),
            Err(e) => {
                println!("{path}: cannot open: {e}");
                continue;
            }
        };
        let (w, h) = img.dimensions();
        let mut prepared = rqrr::PreparedImage::prepare(img);
        let grids = prepared.detect_grids();
        match grids.into_iter().find_map(|g| g.decode().ok()) {
            Some((meta, text)) => println!(
                "{path}: {w}x{h} version {} ecc {:?}: {}",
                meta.version.0, meta.ecc_level, &text
            ),
            None => println!("{path}: {w}x{h} no QR read"),
        }
    }
}

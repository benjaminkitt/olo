//! For the checks in tools/dev (paste-picture-check): puts one copy on the
//! clipboard in several types at once, as a program that copies one thing
//! several ways does, and serves it until something else is copied.
//!
//!   offer MIME FILE [MIME FILE]…
//!
//! Each type is offered with what its FILE holds. `olo-pbcopy` offers one
//! type only.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.len() % 2 != 0 {
        eprintln!("usage: offer MIME FILE [MIME FILE]…");
        std::process::exit(2);
    }
    let mut clip = olo_kit_base::clipboard::Clip::new();
    for pair in args.chunks(2) {
        match std::fs::read(&pair[1]) {
            Ok(data) => clip.push((pair[0].clone(), data.into())),
            Err(e) => {
                eprintln!("offer: {}: {e}", pair[1]);
                std::process::exit(1);
            }
        }
    }
    if let Err(e) = olo_kit_base::clipboard::hold(clip) {
        eprintln!("offer: {e}");
        std::process::exit(1);
    }
}

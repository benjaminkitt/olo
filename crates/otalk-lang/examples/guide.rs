//! Prints the whole guide to the language, or one topic.

fn main() {
    match std::env::args().nth(1) {
        Some(t) => match otalk_lang::guide::topic(&t) {
            Some(text) => print!("{text}"),
            None => print!("{}", otalk_lang::guide::look_up(&t)),
        },
        None => print!("{}", otalk_lang::guide::whole()),
    }
}

use yeelight::cli;

fn main() {
    match cli::parse_args(std::env::args()) {
        Ok(args) => println!("{args:?}"),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
}

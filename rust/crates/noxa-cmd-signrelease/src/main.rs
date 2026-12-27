fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut stdout = std::io::stdout();
    if let Err(err) = noxa_cmd_signrelease::run(&args, &mut stdout) {
        eprintln!("sign release: {err}");
        std::process::exit(1);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(err) = noxa_cmd_mkpatch::run(&args) {
        eprintln!("mkpatch: {err}");
        std::process::exit(1);
    }
}

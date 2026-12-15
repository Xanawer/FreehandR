fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() == 1 && matches!(args[0].as_str(), "--version" | "-V") {
        println!("freehand {}", freehand::runtime::agent::RUST_VERSION);
        return;
    }
    if args.iter().all(|a| a.starts_with("-psn_")) {
        let exe = std::env::current_exe().ok();
        if freehand::cli::opened_as_app(exe.as_deref(), &args) {
            args = vec!["app".to_string()];
        }
    }
    std::process::exit(freehand::cli::main(args));
}

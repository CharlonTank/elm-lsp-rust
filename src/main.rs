fn main() {
    let words = std::env::args_os().map(|word| word.to_string_lossy().into_owned());
    let line: Vec<String> = words.collect();
    std::process::exit(elm_lsp::run(&line));
}

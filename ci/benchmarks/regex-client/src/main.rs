fn main() {
    let pattern = regex::Regex::new(r"\b[a-z]\d+\b").unwrap();
    let found = pattern.find("match a432 here").unwrap();
    println!("{}", found.as_str());
}

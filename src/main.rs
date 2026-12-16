#[cfg_attr(not(test), allow(dead_code))]
mod snapshot;
#[cfg_attr(not(test), allow(dead_code))]
mod store;
mod ui;

fn version_string() -> String {
    format!("rewind {}", env!("CARGO_PKG_VERSION"))
}

fn main() {
    ui::init();
    println!("{}", version_string());
}

#[cfg(test)]
mod tests {
    use super::version_string;

    #[test]
    fn prints_package_version() {
        assert_eq!(
            version_string(),
            format!("rewind {}", env!("CARGO_PKG_VERSION"))
        );
    }
}

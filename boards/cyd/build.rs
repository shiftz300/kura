use std::{env, fs, path::PathBuf};

fn main() {
    // Generate typed esp-hal GPIO fields from the pin table also compiled by
    // SdFat and ESP-IDF. Moving a signal never requires an unsafe GPIO steal.
    let header = "../../include/kura/boards/cyd_sd.h";
    println!("cargo:rerun-if-changed={header}");
    let pins = fs::read_to_string(header).unwrap();
    let fields: Vec<_> = ["SCK", "MISO", "MOSI", "CS"]
        .iter()
        .map(|signal| {
            let name = format!("CYD_SD_{signal}");
            let number = pins
                .lines()
                .find_map(|line| {
                    let mut words = line.split_whitespace();
                    (words.next() == Some("#define") && words.next() == Some(&name))
                        .then(|| words.next()?.parse::<u8>().ok())
                        .flatten()
                })
                .expect("missing numeric GPIO in CYD board header");
            format!("$p.GPIO{number}")
        })
        .collect();
    let bindings = format!(
        "macro_rules! sd_pins {{ ($p:ident) => {{ ({}) }} }}",
        fields.join(",")
    );
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("pins.rs"),
        bindings,
    )
    .unwrap();
}

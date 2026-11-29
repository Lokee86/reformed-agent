#[path = "hermes.rs"]
mod launcher;

fn main() {
    launcher::run()
}

#[cfg(test)]
#[path = "hermes-ultra_coverage_gen.rs"]
mod coverage_gen_bin_hermes_ultra;

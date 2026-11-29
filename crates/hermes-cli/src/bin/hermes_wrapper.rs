#[path = "hermes.rs"]
mod launcher;

fn main() {
    launcher::run()
}

#[cfg(test)]
#[path = "hermes_coverage_gen.rs"]
mod coverage_gen_bin_hermes;

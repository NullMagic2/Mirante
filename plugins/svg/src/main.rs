//! Module: mirante_format_svg::main
//! Purpose: The plugin executable the viewer starts for each file of this format.
//! Created: 2026-12-05
//! Architecture: All protocol handling lives in mirante_plugin::serve.

fn main() -> std::process::ExitCode {
    mirante_plugin::serve(mirante_format_svg::register, env!("CARGO_PKG_VERSION"))
}

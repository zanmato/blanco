// The build dependencies exist only to pin features (see Cargo.toml). Naming
// them here marks them as used, since a package that inherits the workspace
// lints cannot allow cargo's unused dependency lint on its own.
use bitflags as _;
use getrandom as _;
use once_cell as _;
use proc_macro2 as _;
use serde as _;
use serde_core as _;
use serde_json as _;
use syn as _;

fn main() {}

// Generated with windows-bindgen 0.61.1 (matches windows-core 0.61) because the `windows` crate
// ships neither Windows.UI.Xaml nor the Win32 XAML Diagnostics API. To regenerate, from tap/:
//   gen --out src/bindings/xaml.rs --flat --no-comment --filter --etc bindgen/xaml.txt --reference --etc bindgen/reference.txt
//   gen --out src/bindings/diag.rs --flat --implement --no-comment --filter --etc bindgen/diag.txt --reference --etc bindgen/reference.txt
// where `gen` is a two-line binary calling `windows_bindgen::bindgen(std::env::args().skip(1))`.
pub mod diag;
pub mod xaml;

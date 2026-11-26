#![forbid(unsafe_code)]

use serde::Serialize;
use std::io::Write;

// Nickel parses YAML with saphyr-parser. This adapter supplies its YAML writer.
pub fn to_writer(
    mut writer: impl Write,
    value: &(impl Serialize + ?Sized),
) -> Result<(), serde_saphyr::SerializeError> {
    serde_saphyr::to_io_writer(&mut writer, &value)
}

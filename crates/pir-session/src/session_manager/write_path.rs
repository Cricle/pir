/// Write an ALREADY ENCODED JSONL row with ONE `write_all` call.
///
/// INVARIANT: `O_APPEND` atomicity applies per `write`, not per logical row.
/// Writing the JSON and the `\n` in two calls lets a concurrent appender of
/// the same session land a complete row between them, producing a permanently
/// unparseable interleaved line (the loader carries it as unparsed and the
/// migration refuses to write the file back).
pub(crate) fn write_json_row(writer: &mut impl std::io::Write, row: &[u8]) -> std::io::Result<()> {
    writer.write_all(row)
}

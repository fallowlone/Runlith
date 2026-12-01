use prost::Message;

const PAGE_ROWS: u32 = 32;
const PAGE_BYTES: usize = ipc_transport::MAX_FRAME_BYTES - 1024;

/// Bound the work per read and fit the encoded rows in a single reply.
/// Legacy callers get the entire list when it fits.
pub(crate) fn build<R, D: Message, C, E>(
    paginated: bool,
    mut after: Option<C>,
    field_number: u32,
    mut read: impl FnMut(Option<&C>, u32) -> Result<Vec<R>, E>,
    dto: impl Fn(&R) -> D,
    cursor: impl Fn(&R) -> C,
    overflow: impl Fn() -> E,
) -> Result<(Vec<D>, Option<C>), E> {
    let mut output = Vec::new();
    let mut bytes = 0;
    loop {
        let rows = read(after.as_ref(), PAGE_ROWS + 1)?;
        let has_more = rows.len() > PAGE_ROWS as usize;
        for row in rows.iter().take(PAGE_ROWS as usize) {
            let value = dto(row);
            bytes += prost::encoding::message::encoded_len(field_number, &value);
            if bytes > PAGE_BYTES {
                if paginated && !output.is_empty() {
                    return Ok((output, after));
                }
                return Err(overflow());
            }
            output.push(value);
            after = Some(cursor(row));
        }
        if !has_more {
            return Ok((output, None));
        }
        if paginated {
            return Ok((output, after));
        }
    }
}

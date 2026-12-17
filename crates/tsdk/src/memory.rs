use super::*;

/// 内存读写辅助：所有访问都先做边界检查。
pub(super) fn memory_of(caller: &mut Caller<'_, HostState>) -> Option<Memory> {
    match caller.get_export(exports::MEMORY) {
        Some(Extern::Memory(memory)) => Some(memory),
        _ => None,
    }
}

pub(super) fn read_bytes(
    caller: &mut Caller<'_, HostState>,
    ptr: i32,
    len: usize,
) -> Option<Vec<u8>> {
    let memory = memory_of(caller)?;
    let data = memory.data(&*caller);
    let start = usize::try_from(ptr).ok()?;
    let end = start.checked_add(len)?;
    if end > data.len() {
        return None;
    }
    Some(data[start..end].to_vec())
}

pub(super) fn read_c_string(caller: &mut Caller<'_, HostState>, ptr: i32) -> Option<String> {
    let memory = memory_of(caller)?;
    let data = memory.data(&*caller);
    let start = usize::try_from(ptr).ok()?;
    if start >= data.len() {
        return None;
    }
    let rest = &data[start..];
    let end = rest.iter().position(|&byte| byte == 0)?;
    String::from_utf8(rest[..end].to_vec()).ok()
}

pub(super) fn write_bytes(
    caller: &mut Caller<'_, HostState>,
    ptr: i32,
    value: &[u8],
    capacity: usize,
) -> bool {
    if value.len() > capacity {
        return false;
    }
    let Some(memory) = memory_of(caller) else {
        return false;
    };
    let start = match usize::try_from(ptr) {
        Ok(value) => value,
        Err(_) => return false,
    };
    let data = memory.data_mut(&mut *caller);
    let Some(end) = start.checked_add(value.len()) else {
        return false;
    };
    if end > data.len() {
        return false;
    }
    data[start..end].copy_from_slice(value);
    true
}

/// 写入 C 字符串（含结尾 0），返回是否成功。对应 JS 的 `writeCString`。
pub(super) fn write_c_string(
    caller: &mut Caller<'_, HostState>,
    value: &str,
    ptr: i32,
    capacity: usize,
) -> bool {
    let bytes = value.as_bytes();
    let Some(required) = bytes.len().checked_add(1) else {
        return false;
    };
    if required > capacity {
        return false;
    }
    let Ok(len_i32) = i32::try_from(bytes.len()) else {
        return false;
    };
    let Some(nul_ptr) = ptr.checked_add(len_i32) else {
        return false;
    };
    if !write_bytes(caller, ptr, bytes, capacity) {
        return false;
    }
    write_bytes(caller, nul_ptr, &[0], capacity - bytes.len())
}

/// 写入诊断调用栈：当栈文本超过容量时按 UTF-8 字符边界安全截断，返回含结尾 `0` 的字节数。
pub(super) fn write_diagnostic_stack(
    caller: &mut Caller<'_, HostState>,
    stack: &str,
    ptr: i32,
    capacity: usize,
) -> i32 {
    if ptr <= 0 || capacity == 0 {
        return 0;
    }
    let max_bytes = capacity - 1;
    let mut end = stack.len().min(max_bytes);
    while end > 0 && !stack.is_char_boundary(end) {
        end -= 1;
    }
    let Ok(end_i32) = i32::try_from(end) else {
        return 0;
    };
    let Some(nul_ptr) = ptr.checked_add(end_i32) else {
        return 0;
    };
    let slice = &stack.as_bytes()[..end];
    if !write_bytes(caller, ptr, slice, capacity) {
        return 0;
    }
    if !write_bytes(caller, nul_ptr, &[0], capacity - end) {
        return 0;
    }
    end_i32.saturating_add(1)
}

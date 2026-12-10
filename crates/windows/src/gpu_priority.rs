//! Graphics card scheduling priority. While a game is captured, Rosorah and its encoder step
//! back so the game's frames are drawn first and Rosorah's work fills the gaps.
use std::os::windows::io::RawHandle;

#[link(name = "gdi32")]
unsafe extern "system" {
    fn D3DKMTSetProcessSchedulingPriorityClass(process: RawHandle, class: i32) -> i32;
}
const BELOW_NORMAL: i32 = 1;
const NORMAL: i32 = 2;

/// Puts a process's graphics card work below a normal process's (a game's), or back to normal.
/// Lowering needs no administrator rights.
pub fn set(process: RawHandle, below_normal: bool) -> std::io::Result<()> {
    let status = unsafe { D3DKMTSetProcessSchedulingPriorityClass(process, if below_normal { BELOW_NORMAL } else { NORMAL }) };
    if status != 0 {
        return Err(std::io::Error::other(format!("NTSTATUS {status:#010x}")));
    }
    Ok(())
}
/// Whether Rosorah steps back at all: `ROSORAH_GPU_PRIORITY=normal` keeps the normal priority,
/// for comparing a game's frame rate with and without it.
pub fn enabled() -> bool {
    std::env::var("ROSORAH_GPU_PRIORITY").map_or(true, |v| !v.eq_ignore_ascii_case("normal"))
}
/// The same for Rosorah itself.
pub fn set_own(below_normal: bool) -> std::io::Result<()> {
    // GetCurrentProcess()'s pseudo handle.
    set(-1isize as RawHandle, below_normal)
}
#[cfg(test)]
mod tests {
    #[test]
    fn steps_back_and_returns_to_normal() {
        super::set_own(true).unwrap();
        super::set_own(false).unwrap();
    }
}

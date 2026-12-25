//! Batched Unicode input for direct paste on Windows (fork addition).
//!
//! enigo sends one synthetic event per character and costs about a millisecond
//! per character; a long transcript took over a second. This builds the whole
//! `SendInput` event list up front and sends it in modest batches instead.

/// Types `text` straight into the focused control as Unicode key input, in
/// batches, instead of one synthetic keystroke per character.
pub fn send_text_unicode(text: &str) -> Result<(), String> {
    // Win32 INPUT / KEYBDINPUT layouts (x64 and ARM64).
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeybdInput {
        w_vk: u16,
        w_scan: u16,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    union InputUnion {
        ki: KeybdInput,
        // MOUSEINPUT is the largest member and sets the union's size.
        _mouse: [usize; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Input {
        r#type: u32,
        u: InputUnion,
    }

    const INPUT_KEYBOARD: u32 = 1;
    const KEYEVENTF_KEYUP: u32 = 0x0002;
    const KEYEVENTF_UNICODE: u32 = 0x0004;
    const VK_RETURN: u16 = 0x0D;
    const VK_TAB: u16 = 0x09;
    /// Events per SendInput call: small enough that no app or hook drops the
    /// tail of a burst, large enough that a long transcript is a few calls.
    const BATCH: usize = 64;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SendInput(count: u32, inputs: *const Input, size: i32) -> u32;
    }

    let event = |vk: u16, scan: u16, flags: u32| Input {
        r#type: INPUT_KEYBOARD,
        u: InputUnion {
            ki: KeybdInput {
                w_vk: vk,
                w_scan: scan,
                dw_flags: flags,
                time: 0,
                dw_extra_info: 0,
            },
        },
    };

    let mut events: Vec<Input> = Vec::with_capacity(text.len() * 2 + 8);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            // "\r\n" and a lone "\r" or "\n" each become one Enter.
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                events.push(event(VK_RETURN, 0, 0));
                events.push(event(VK_RETURN, 0, KEYEVENTF_KEYUP));
            }
            '\n' => {
                events.push(event(VK_RETURN, 0, 0));
                events.push(event(VK_RETURN, 0, KEYEVENTF_KEYUP));
            }
            '\t' => {
                events.push(event(VK_TAB, 0, 0));
                events.push(event(VK_TAB, 0, KEYEVENTF_KEYUP));
            }
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    events.push(event(0, *unit, KEYEVENTF_UNICODE));
                    events.push(event(0, *unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
            }
        }
    }

    let size = std::mem::size_of::<Input>() as i32;
    for batch in events.chunks(BATCH) {
        let sent = unsafe { SendInput(batch.len() as u32, batch.as_ptr(), size) };
        if sent != batch.len() as u32 {
            return Err(format!(
                "SendInput accepted {sent} of {} key events: {}",
                batch.len(),
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

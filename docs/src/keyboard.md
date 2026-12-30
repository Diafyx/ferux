# Keyboard

This chapter describes how Ferux reads a PS/2 keyboard. The work is split in two:

- The driver in `ferux-core/src/keyboard.rs` talks to the hardware and delivers raw bytes. It needs I/O port access, so it is in the trusted core.
- The decoder in `kernel/src/keyboard.rs` turns the bytes into key events with the US keyboard layout. It has no `unsafe` code.

## The path of a key press

1. The keyboard sends a byte to the PS/2 controller, which raises line 1 of the first PIC.
2. The interrupt reaches the CPU core on vector 33, in the same way as [a timer interrupt](interrupts.md#the-path-of-a-timer-interrupt).
3. The interrupt handler takes the byte from the controller and puts it in a queue.
4. The handler wakes the thread that waits in `keyboard::read`, and this thread takes the byte out of the queue.
5. The decoder turns the byte into a key event, and the kernel logs it.

The handler does only the short part of the work, so it keeps interrupts off for a short time. Decoding the byte and writing the log line, which is slow, are left to that thread. The log also turns interrupts off while it writes, so timer ticks can still be lost there, see [Lost ticks](interrupts.md#lost-ticks).

## The controller

The PS/2 controller, the i8042, has a data port at `0x60`, and a port at `0x64` that returns its status and takes its commands. `keyboard::init` sets it up:

1. Turn off the keyboard port and the mouse port, and throw away old bytes.
2. Write the configuration: keyboard port on, mouse port off, no interrupts, and *translation* on. Keyboards send scan code set 2 by default, and the controller translates it to set 1. Ferux reads the configuration back, to check that translation is on.
3. Reset the keyboard and wait for the result of its self-test, then tell it to send scan codes.
4. Turn on the keyboard interrupt in the controller, and unmask line 1 of the PIC.

The controller can also test itself and its keyboard port. Ferux runs neither test, because on some machines they fail or cause problems, although the keyboard works. The steps above check what Ferux needs: the controller answers, translation is on, and the keyboard passes its own test. Unit tests run these steps on a model of a controller, because the controller in QEMU always passes both tests.

Every wait has a time limit, so a missing or broken controller or keyboard cannot stop the boot. The limits are counted in timer ticks: the setup checks the status, sleeps until the next tick, and checks again. Other [threads](threads.md#sleeping) run while it sleeps. If threads are not started, the whole CPU core sleeps instead. It always checks once more after the limit, because other threads can run in between, for longer than the limit. This works only if ticks arrive. So `keyboard::init` first waits for one tick with [`timer::wait_for_tick`](interrupts.md#a-timer-that-gives-no-interrupts), which has a time limit of its own that needs no ticks. If no tick arrives, `keyboard::init` returns the error `NoTicks` and does not touch the controller.

If the setup fails, the kernel logs a warning with the reason and continues without a keyboard:

```text
[WARN ] No PS/2 keyboard: NoController
```

`NoController` means that nothing answers at the controller's ports. The other reasons are the variants of `ferux_core::keyboard::Error`.

Ferux does not use the mouse port, and it does not set the lights on the keyboard.

## The queue

The queue holds 64 bytes. If it is full, new bytes are dropped until the queue has been emptied. If the last dropped byte is in the middle of a scan code, the rest of that scan code is dropped too, because it would look like another key. `keyboard::read` then returns the number of dropped bytes, at the place where they are missing. The kernel logs a warning and treats all keys as released, because a dropped byte may have said that a key came up.

`keyboard::read` waits in a [`WaitQueue`](threads.md#waiting-for-an-event). It checks the queue of bytes with interrupts off, and they stay off until another thread runs. So a key press can never arrive unnoticed between the check and the wait. Only a thread can wait like this, so `read` panics if threads are not started. The kernel reads the keyboard in a thread of its own, `keyboard`.

## Key events

A key sends its *scan code* when it goes down, and the same code plus `0x80` when it comes up. Keys that the first PC keyboard did not have, such as the arrow keys, send the byte `0xE0` in front.

`Decoder::decode` takes one byte at a time and returns a `KeyEvent` when a scan code is complete:

| Field | Meaning |
|---|---|
| `key` | The key, by what is printed on it, such as `Char('a')`, `Enter` or `F(1)` |
| `action` | `Pressed`, `Repeated` while the key is held down, or `Released` |
| `character` | The printable character that the key types, if any |
| `ctrl`, `alt` | Whether a Ctrl or Alt key is held |

The decoder knows every key of a full-size US keyboard:

- Shift changes letters, digits and symbols. Caps Lock changes only letters, and Shift reverses it.
- The digits and the point of the number pad type characters when Num Lock is on, and Shift reverses that. Num Lock is off at the start.
- While Ctrl or Alt is held, a key types no character.
- Pause and Print Screen send longer sequences, which give one key each.
- A key that the decoder does not know is reported with its scan code.

## The log

The kernel logs one line for each key press, with the character or the name of the key. Holding a key down gives only one line:

```text
[INFO ] Key: 'h'
[INFO ] Key: LeftShift
[INFO ] Key: 'I'
[INFO ] Key: F1
```

To try it, run `cargo xtask run`, click into the QEMU window, and type.

## Testing

| Test case | Checks |
|---|---|
| `keyboard` | The test kernel compares 21 key presses with the keys and characters it expects. It also checks that `keyboard::init` is refused before the timer starts, with interrupts off and a second time, and that only the timer and keyboard lines are unmasked. |
| `keyboard_log` | The Ferux kernel logs the keys that are pressed after the boot. |
| `keyboard_missing` | Without a PS/2 controller (`-machine i8042=off`), the Ferux kernel logs the warning and still finishes the boot. |

The test runner presses the keys with the `sendkey` command of the QEMU monitor. It listens on a free local TCP port, and QEMU connects to it. See [Testing](testing.md#pressing-keys).

Unit tests check the queue, also with bytes dropped at every place in a sequence of scan codes, a wait during which other threads run for a long time, the controller configuration, the characters of the main block with Shift and Caps Lock, the number pad, the sequences with more than one byte, and that no byte sequence makes the decoder panic.

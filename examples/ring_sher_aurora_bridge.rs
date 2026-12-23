//! Example showing how SHER-Input ring buffer connects to SHER-Aurora dispatcher.
//! This is illustrative; in practice use the aurora-gtk input module with sher-input feature.

use sher_input_core::{InputRingBuffer, RawInputEvent};

fn main() {
    // One producer handle and one consumer handle; each can move to its own thread.
    let (mut producer, mut consumer) = InputRingBuffer::<RawInputEvent, 256>::channel();
    // Producer (kernel/ISR side)
    let _ = producer.push(RawInputEvent {
        event_type: 1, // EV_KEY
        code: 30,      // KEY_A
        value: 1,      // press
        timestamp: 123456789,
    });
    // Consumer (compositor side)
    if let Some(ev) = consumer.pop() {
        println!("event: type={} code={} val={}", ev.event_type, ev.code, ev.value);
    }
}

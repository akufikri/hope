use std::io::{self, Read};

fn main() {
    std::process::Command::new("/usr/bin/true").status().unwrap();
    let mut frame = Vec::new();
    io::stdin().read_to_end(&mut frame).unwrap();
    assert!(frame.len() >= 4);
    let length = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
    assert_eq!(length, frame.len() - 4);
    let input = std::str::from_utf8(&frame[4..]).unwrap();
    let key = "\"value\":";
    let start = input.find(key).unwrap() + key.len();
    let digits: String = input[start..].trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
    let value: u64 = digits.parse().unwrap();
    println!("{{\"value\":{},\"worker\":\"rust\"}}", value + 1);
}

// Spike 1: does keyring-rs v4 read/write the same OS entries that
// @napi-rs/keyring 1.3 (used by the Node backend) reads/writes?
// Usage: spike-keyring get|set|delete <slot> [password]
use keyring::Entry;

const SERVICE: &str = "dev.omnisql";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (op, slot) = (args[1].as_str(), args[2].as_str());
    let entry = Entry::new(SERVICE, slot).expect("entry");
    match op {
        "get" => match entry.get_password() {
            Ok(p) => println!("rust get: {p}"),
            Err(e) => println!("rust get error: {e}"),
        },
        "set" => {
            entry.set_password(&args[3]).expect("set");
            println!("rust set ok");
        }
        "delete" => {
            entry.delete_credential().expect("delete");
            println!("rust delete ok");
        }
        _ => panic!("unknown op"),
    }
}

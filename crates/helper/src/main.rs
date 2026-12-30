fn main() {
    // Task 1: prove the embedded driver links and starts.
    match cua_driver_sdk::CuaDriver::create(None) {
        Ok(_) => println!("driver ok"),
        Err(e) => println!("driver error: {e}"),
    }
}

// android/smoke-test.sh as a program: `playout-android-smoke-test <folder with the .apk>` (src/smoke_test.rs).

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(playout_android::smoke_test::main(&args));
}

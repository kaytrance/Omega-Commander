# Archive fixtures

Small archives for the tests in `src/archive.rs`.

- `nested.7z` was made for this project with 7-Zip. It holds `top.txt` and
  `docs/note.txt`.
- `solid.rar` comes from the [rars](https://crates.io/crates/rars) crate's
  test fixtures (Apache-2.0). It holds `hello.txt` and `tiny.txt`.
- `method1.arj` comes from the [unarc-rs](https://crates.io/crates/unarc-rs)
  crate's test fixtures (MIT or Apache-2.0). It holds one file, `LICENSE`.
- `zipcrypto.zip` (made with Info-ZIP `zip -P`) and `encrypted.7z` (made
  with 7-Zip `-p`, AES) hold `secret.txt`. The password of both is `pass123`.

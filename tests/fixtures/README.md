# Test fixtures

`test-ec-key.pem` is a throwaway P-256 key, generated for the test suite only
and used nowhere else. The fake OpenID Connect provider in `tests/sign_in.rs`
signs ID tokens with it, and the Apple adapter's unit tests sign client
secrets with it.

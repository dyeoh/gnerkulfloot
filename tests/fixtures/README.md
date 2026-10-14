# Test fixtures

`test-ec-key.pem` is a throwaway P-256 key, generated for the test suite only
and used nowhere else. The fake OpenID Connect provider in `tests/sign_in.rs`
signs ID tokens with it, and the Apple adapter's unit tests sign client
secrets with it.

`easyparcel/` holds real answers from EasyParcel's sandbox (Open API
2026-09), recorded once and served by the fake EasyParcel in
`tests/easyparcel.rs`. `quotations.json` prices one parcel (1 kg, 20×15×10 cm)
from Kuching (93000) to Kuala Lumpur (50450), and one (1.5 kg) within Kuching.
They hold no tokens or personal data.

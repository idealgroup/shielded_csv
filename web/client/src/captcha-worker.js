// Solves the wallet server's proof-of-work challenge (captcha.js) off the
// page's thread: altcha-lib's own worker loop, over Argon2id.
import { handler } from "altcha-lib/workers/shared";
import { deriveKey } from "./argon2-key.js";

handler({ deriveKey });

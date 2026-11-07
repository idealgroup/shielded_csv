// Solves the wallet server's proof-of-work challenge (captcha.js) off the
// page's thread: altcha-lib's own worker loop, over the browser's PBKDF2.
import { handler } from "altcha-lib/workers/shared";
import { deriveKey } from "altcha-lib/algorithms/web/pbkdf2";

handler({ deriveKey });

// Gift recovery orchestration over the SDK and browser adapters.
// Its saved account stays with the SDK until the destination verifies credit.
const PENDING_GIFT_KEY = "glass_pending_gift";
const PENDING_GIFT_PREFIX = "glass_pending_gift_";
const GIFT_SECRET = /^[0-9a-f]{32}$/i;
const GIFT_WAIT_MS = 15 * 60 * 1000;
const GIFT_RETRY_MS = 5000;

export function isGiftSecret(value) {
  return GIFT_SECRET.test(String(value || ""));
}


export function createGiftClaims({
  storage, network, defaultCourier, walletDriver, ensureReady, glassWallet,
  takeRequest, createInvoice, withGiftLock, now = Date.now,
  waitMs = GIFT_WAIT_MS, retryMs = GIFT_RETRY_MS,
  sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
}) {
  const { serialized, requireWallet } = walletDriver;
  const claiming = new Map();

  function pendingKey(secret) {
    return PENDING_GIFT_PREFIX + glassWallet.gift_address(network, secret);
  }

  function pendingGifts() {
    try {
      const secrets = [];
      const legacy = storage.getItem(PENDING_GIFT_KEY);
      if (isGiftSecret(legacy)) secrets.push(legacy);
      for (let i = 0; i < storage.length; i++) {
        const key = storage.key(i);
        if (!key?.startsWith(PENDING_GIFT_PREFIX)) continue;
        const secret = storage.getItem(key);
        if (isGiftSecret(secret) && key === pendingKey(secret)) secrets.push(secret);
      }
      return [...new Set(secrets)];
    } catch {
      return [];
    }
  }

  function rememberGift(secret) {
    storage.setItem(pendingKey(secret), secret);
  }

  function forgetGift(secret) {
    storage.removeItem(pendingKey(secret));
  }

  function finishGift(secret) {
    forgetGift(secret);
    if (storage.getItem(PENDING_GIFT_KEY) === secret) storage.removeItem(PENDING_GIFT_KEY);
  }

  async function giftStatus(secret) {
    await ensureReady();
    return glassWallet.gift_status({ ...network, courier: defaultCourier }, secret);
  }

  function claimGift(secret, onProgress = () => {}) {
    if (!claiming.has(secret)) {
      claiming.set(
        secret,
        sweepGift(secret, onProgress).finally(() => claiming.delete(secret)),
      );
    }
    return claiming.get(secret);
  }

  async function sweepGift(secret, onProgress) {
    await ensureReady();
    if (!defaultCourier) throw new Error("This network has no courier to receive a gift through");
    // The legacy entry already holds the secret. Keep it until a confirmed
    // outcome, even if this attempt times out on another network.
    const legacy = storage.getItem(PENDING_GIFT_KEY) === secret;
    if (!legacy) rememberGift(secret);
    const issued = (await takeRequest()) ?? (await createInvoice()).encoded_invoice;
    const request = glassWallet.with_courier(network, issued, defaultCourier);
    // Tabs sweep one at a time: the account signs its state once, and a second
    // tab then finds the first one's keyfile.
    const lockName = `glass-gift-${glassWallet.gift_address(network, secret)}`;
    let delivered = false;
    let alreadyReceived = false;
    const sweep = () => {
      const body = async () => {
        // Read under the gift lock: another tab may have started its sweep
        // while this one waited. Its saved keyfile must survive until credit.
        const resuming = storage.getItem(`glass_gift_${glassWallet.gift_address(network, secret)}`) !== null;
        if (!resuming) {
          const status = (await giftStatus(secret).catch(() => null))?.status;
          if (status === "claimed") {
            alreadyReceived = true;
            return true;
          }
          // Without a saved sweep, the legacy secret has no network label.
          // Wait for a gift at this address before opening a sweep account.
          if (legacy && status !== "ready") return false;
        }
        const result = await glassWallet.sweep_gift({ ...network, courier: defaultCourier }, secret, request, 120_000);
        if (!result.delivered) return false;
        delivered = true;
        if (!result.coin) throw new Error("The gift's delivered payment has no coin identifier");
        onProgress("receiving");
        const credited = await serialized(async () => {
          const w = requireWallet();
          const received = () => w.history().some((t) => t.direction === "received" && t.coin === result.coin);
          // A background pull or another tab may have credited it already.
          if (received()) return true;
          try {
            w.set_courier(defaultCourier);
            await w.receive();
          } finally {
            w.set_courier(network.courier ?? undefined);
          }
          return received();
        });
        if (!credited) throw new Error("Gift delivered; waiting for your wallet to verify it");
        // Retain the gift keyfile until credit is verified, including across
        // reloads after delivery. The next retry must identify the same coin.
        glassWallet.clear_gift(network, secret);
        return true;
      };
      return withGiftLock(lockName, body);
    };
    const deadline = now() + waitMs;
    for (;;) {
      try {
        onProgress("sweeping");
        if (await sweep()) break;
        if (now() > deadline) throw new Error("This gift is still landing. Open the link again to finish receiving it.");
      } catch (e) {
        // Operator action cannot be recovered by polling. Keep the gift's
        // saved account and recovery entry for a later explicit claim.
        if (e?.publisherCode === "PersistenceRequired") throw e;
        if (e?.giftCode === "AlreadySwept") {
          try {
            finishGift(secret);
          } catch {}
          return { alreadyReceived: true };
        }
        if (now() > deadline) {
          const empty = e?.giftCode === "NothingToSweep";
          if (empty) forgetGift(secret);
          throw new Error(empty ? "This gift has not arrived, or its 7 days at the courier are up" : e?.message || String(e));
        }
        onProgress(delivered ? "receiving" : "waiting");
      }
      await sleep(retryMs);
    }
    try {
      finishGift(secret);
    } catch {}
    return { alreadyReceived };
  }

  return { pendingGifts, rememberGift, forgetGift, giftStatus, claimGift, sweepGift };
}

// Gift recovery orchestration over the SDK and browser adapters.
// Its saved account stays with the SDK until the destination verifies credit.
const PENDING_GIFT_KEY = "shielded_csv_pending_gift";
const PENDING_GIFT_PREFIX = "shielded_csv_pending_gift_";
// A legacy entry found to hold nothing on a network, by its address there:
// the time it was found so.
const LEGACY_ABSENT_PREFIX = "shielded_csv_legacy_gift_absent:";
// How long that finding stands. A gift can land later than a claim waits.
const LEGACY_ABSENT_MS = 24 * 60 * 60 * 1000;
const SWEEP_KEYFILE_PREFIX = "shielded_csv_gift_";
const GIFT_SECRET = /^[0-9a-f]{32}$/i;
const GIFT_WAIT_MS = 15 * 60 * 1000;
const GIFT_RETRY_MS = 5000;

export function isGiftSecret(value) {
  return GIFT_SECRET.test(String(value || ""));
}


export function createGiftClaims({
  storage, network, defaultCourier, walletDriver, ensureReady, shieldedCsvWallet,
  takeRequest, createInvoice, withGiftLock, signSweep, now = Date.now,
  waitMs = GIFT_WAIT_MS, retryMs = GIFT_RETRY_MS, absentMs = LEGACY_ABSENT_MS,
  sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
}) {
  // `bound(view, fn)`: `fn(wallet)` in a wallet turn, only while the wallet
  // open is still the one `view` names (wallet-driver.js).
  const { bound } = walletDriver;
  const claiming = new Map();
  const addresses = new Map();

  // The address the gift `secret` names on this network: the same secret
  // names another on every other. Throws until the wasm has loaded. Deriving
  // it builds the gift's wallet, and Activity asks for every gift it lists
  // at each render, so each is derived once.
  function giftAddress(secret) {
    let address = addresses.get(secret);
    if (address === undefined) addresses.set(secret, (address = shieldedCsvWallet.gift_address(network, secret)));
    return address;
  }

  // Whether the giver's record `gift` is of a gift made on this network: it
  // carries the address its secret named where it was made. A record of
  // another network, or one that says nothing of where it was made, is not
  // (false): its link, opened on this site, would look at an address nothing
  // was paid to. Until the wasm has loaded, a record that carries an address
  // cannot be told either way (undefined): its row offers nothing until it
  // can, neither the link nor the removal of the gift's secret.
  function givenHere(gift) {
    if (typeof gift?.address !== "string") return false;
    try {
      return gift.address === giftAddress(gift.secret);
    } catch {
      return undefined;
    }
  }

  // For a giver's record saved without the address (`givenHere`), by a
  // build from before records carried it: the address its secret names on
  // this network when this network shows the gift was made here, else null.
  // The evidence is what this network has verified: the wallet open here,
  // which is this network's, having paid that address (`paidTo`), or the
  // gift's claim attested on this network. A coin proof waiting at the
  // courier (`ready`) is not: it is read before it is verified, and the
  // address, once saved, hides the gift's link on the network it was made
  // on for good. A gift that shows neither may be another network's, and
  // its link is not offered. Throws until the wasm has loaded.
  async function locateGiven(secret, paidTo) {
    const address = giftAddress(secret);
    if (await paidTo(address).catch(() => false)) return address;
    const status = (await giftStatus(secret).catch(() => null))?.status;
    return status === "claimed" ? address : null;
  }

  function pendingKey(secret) {
    return PENDING_GIFT_PREFIX + giftAddress(secret);
  }

  // The legacy entry names no network, so nothing here may discard its
  // secret: on the network it was made for it is still a gift to sweep. But
  // once a claim on this network has waited out its time and found nothing at
  // this network's address, the entry is set aside here for a day, and a page
  // opening in that time does not resume it. After it the address is looked
  // at again, for a gift that landed late. Opening the gift's link tries it
  // at once.
  function absentKey(secret) {
    return LEGACY_ABSENT_PREFIX + giftAddress(secret);
  }

  // The account a sweep of `secret` saved here, kept until its coin is
  // credited. While one is saved the gift is known to be on this network.
  function sweepSaved(secret) {
    return storage.getItem(SWEEP_KEYFILE_PREFIX + giftAddress(secret)) !== null;
  }

  // Whether the legacy entry `secret` is set aside now. Never while a sweep
  // of it is saved: that one found the gift, and has to be finished.
  function setAside(secret) {
    if (sweepSaved(secret)) return false;
    const found = Number(storage.getItem(absentKey(secret)) ?? NaN);
    return Math.abs(now() - found) < absentMs;
  }

  function pendingGifts() {
    try {
      const secrets = [];
      const legacy = storage.getItem(PENDING_GIFT_KEY);
      if (isGiftSecret(legacy) && !setAside(legacy)) secrets.push(legacy);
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
    storage.removeItem(absentKey(secret));
    if (storage.getItem(PENDING_GIFT_KEY) === secret) storage.removeItem(PENDING_GIFT_KEY);
  }

  async function giftStatus(secret) {
    await ensureReady();
    return shieldedCsvWallet.gift_status({ ...network, courier: defaultCourier }, secret);
  }

  // Sweep the gift `secret` into the wallet `view` names, the one open as
  // the claim began: every step of that wallet's (its destination, the
  // signature, the credit) runs only while it is still that one, so a
  // wallet another tab installs meanwhile, another copy of the same seed
  // included, stops the claim before a destination is chosen in it. The
  // gift stays saved, for a claim begun in the wallet open then.
  function claimGift(view, secret, onProgress = () => {}) {
    if (!claiming.has(secret)) {
      claiming.set(
        secret,
        sweepGift(view, secret, onProgress).finally(() => claiming.delete(secret)),
      );
    }
    return claiming.get(secret);
  }

  async function sweepGift(view, secret, onProgress) {
    await ensureReady();
    if (!defaultCourier) throw new Error("This network has no courier to receive a gift through");
    // The legacy entry already holds the secret. Keep it until a confirmed
    // outcome, even if this attempt times out on another network.
    const legacy = storage.getItem(PENDING_GIFT_KEY) === secret;
    if (!legacy) rememberGift(secret);
    // The secret is kept for this wallet now: a copy the caller holds
    // elsewhere (the landing's) can go.
    onProgress("saved");
    const giftNetwork = { ...network, courier: defaultCourier };
    let issued = (await takeRequest()) ?? (await createInvoice(view)).encoded_invoice;
    // Tabs sweep one at a time: the account signs its state once, and a second
    // tab then finds the first one's keyfile.
    const lockName = `shielded-csv-gift-${giftAddress(secret)}`;
    let delivered = false;
    let alreadyReceived = false;
    // The coin the sweep paid into the wallet: how Activity tells a gift's
    // returned coin from another payment received.
    let coin = null;
    const sweep = () => {
      const body = async () => {
        // Read under the gift lock: another tab may have started its sweep
        // while this one waited. Its saved keyfile must survive until credit.
        const resuming = sweepSaved(secret);
        if (!resuming) {
          const status = (await giftStatus(secret).catch(() => null))?.status;
          if (status === "claimed") {
            alreadyReceived = true;
            return true;
          }
          // Without a saved sweep, the legacy secret has no network label.
          // Wait for a gift at this address before opening a sweep account.
          // An answer that nothing is there is the sweep's own verdict, so
          // the wait ends as an empty sweep does; no answer decides nothing.
          if (legacy && status === "not_ready") {
            throw Object.assign(new Error("No gift at this address yet"), { giftCode: "NothingToSweep" });
          }
          if (legacy && status !== "ready") return false;
        }
        // A gift is at this address after all: the entry is not set aside.
        if (legacy) {
          try {
            storage.removeItem(absentKey(secret));
          } catch {}
        }
        // Network preparation, publication and delivery run without the
        // receiving wallet lock. Only checking the destination and saving
        // the signature take that lock. A signed sweep resumes as saved,
        // and `sweep_gift` never signs: if the saved signature turns out
        // dead (its anchor went stale before it was published), it is
        // dropped there and the sweep comes back unsigned (`SweepUnsigned`),
        // to be prepared again, so its destination is checked under the
        // lock before the new signature as before the first.
        let result;
        for (let round = 0; ; round++) {
          const prepared = await shieldedCsvWallet.prepare_gift_sweep(giftNetwork, secret);
          if (prepared) {
            try {
              await signSweep(view, issued, prepared.recipient(), async (destination, w) => {
                await prepared.sign(w.with_courier(destination, defaultCourier));
                issued = destination;
              });
            } finally {
              prepared.free();
            }
          }
          try {
            result = await shieldedCsvWallet.sweep_gift(giftNetwork, secret, 120_000);
            break;
          } catch (e) {
            if (e?.giftCode !== "SweepUnsigned" || round > 0) throw e;
          }
        }
        if (!result.delivered) return false;
        delivered = true;
        if (!result.coin) throw new Error("The gift's delivered payment has no coin identifier");
        coin = result.coin;
        onProgress("receiving");
        const credited = await bound(view, async (w) => {
          const received = () => w.history().some((t) => t.direction === "received" && t.coin === result.coin);
          // A background pull or another tab may have credited it already.
          if (received()) return true;
          w.set_collect_couriers([defaultCourier]);
          await w.receive();
          return received();
        });
        if (!credited) throw new Error("Gift delivered; waiting for your wallet to verify it");
        // Retain the gift keyfile until credit is verified, including across
        // reloads after delivery. The next retry must identify the same coin.
        shieldedCsvWallet.clear_gift(network, secret);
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
        // Nor can a claim whose wallet was replaced: it is that wallet's.
        if (e?.publisherCode === "PersistenceRequired" || e?.giftCode === "GiftDestinationMissing" || e?.walletChanged) throw e;
        if (e?.giftCode === "AlreadySwept") {
          try {
            finishGift(secret);
          } catch {}
          return { alreadyReceived: true, coin: null };
        }
        if (now() > deadline) {
          const empty = e?.giftCode === "NothingToSweep";
          if (empty) {
            forgetGift(secret);
            if (storage.getItem(PENDING_GIFT_KEY) === secret) storage.setItem(absentKey(secret), String(now()));
          }
          throw new Error(empty ? "This gift has not arrived, or its 7 days at the courier are up" : e?.message || String(e));
        }
        onProgress(delivered ? "receiving" : "waiting");
      }
      await sleep(retryMs);
    }
    try {
      finishGift(secret);
    } catch {}
    return { alreadyReceived, coin };
  }

  return { pendingGifts, rememberGift, forgetGift, giftAddress, givenHere, locateGiven, giftStatus, claimGift, sweepGift };
}

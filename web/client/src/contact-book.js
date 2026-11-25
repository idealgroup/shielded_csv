// Helpers over the wallet's contact list (`GlassWallet.contacts()`,
// `requests()`), which hold what the app shows by name.

// A request or card as parsed, by its text; read once each.
const parsed = new Map();
function parsedOf(parse, text) {
  if (!parsed.has(text)) parsed.set(text, Promise.resolve(parse(text)).catch(() => null));
  return parsed.get(text);
}

// `{ [value of key]: contact id }` for `texts`, `[text, contact id]` pairs.
async function index(parse, texts, key) {
  const known = {};
  await Promise.all(texts.map(async ([text, id]) => {
    const value = (await parsedOf(parse, text))?.[key];
    if (value) known[value] = id;
  }));
  return known;
}

const fromContacts = (requested) => requested.filter((r) => r.from !== null && r.from !== undefined).map((r) => [r.request, r.from]);

// `{ [address]: contact id }` for this wallet's own addresses that it gave
// a contact: the requests it sent them. A coin received at one came from
// that contact, as far as anyone can tell. Not a contact's card or the
// requests it sent, which name addresses of the contact's choosing: a
// request can name an address this wallet gave someone else.
export function contactAddresses(contacts, parse) {
  return index(parse, contacts.flatMap((c) => c.requests.map((r) => [r.request, c.id])), "address");
}

// `{ [mailbox]: contact id }` for the mailboxes a payment to a contact goes
// to: its card and the requests it sent this wallet that are still listed.
// Not the requests this wallet sent it, which pay this wallet. Anyone can
// pair a contact's address with a mailbox of their own, so only the mailbox
// says a payment reaches the contact.
export function contactMailboxes(contacts, requested, parse) {
  return index(parse, [...contacts.map((c) => [c.card, c.id]), ...fromContacts(requested)], "mailbox");
}

// The contact a payment request text is from or for: the card of one, or a
// request one sent this wallet. A request that pays a contact's address but
// is not one of these tells nothing: anyone can post one.
export function contactOfRequest(contacts, requested, text) {
  const card = contacts.find((c) => c.card === text);
  if (card) return card;
  const from = requested.find((r) => r.request === text)?.from;
  return from === undefined || from === null ? null : contacts.find((c) => c.id === from) ?? null;
}

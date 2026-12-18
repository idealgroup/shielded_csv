// Helpers over the wallet's contact list (`ShieldedCsvWallet.contacts()`), which
// holds what the app shows by name. Whom a payment goes to, or is paid again
// to, is the wallet's to say (`payee`, `pay_again_to`), not these helpers'.

// A request or card as parsed, by the parser and the text; read once each.
// What one parser made is never another's.
const parsed = new WeakMap();
function parsedOf(parse, text) {
  if (!parsed.has(parse)) parsed.set(parse, new Map());
  const known = parsed.get(parse);
  if (!known.has(text)) known.set(text, Promise.resolve(parse(text)).catch(() => null));
  return known.get(text);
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

// `{ [address]: contact id }` for this wallet's own addresses that it gave
// a contact: the requests it sent them. A coin received at one came from
// that contact, as far as anyone can tell. Not a contact's card or the
// requests it sent, which name addresses of the contact's choosing: a
// request can name an address this wallet gave someone else.
export function contactAddresses(contacts, parse) {
  return index(parse, contacts.flatMap((c) => c.requests.map((r) => [r.request, c.id])), "address");
}

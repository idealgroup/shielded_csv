// Helpers over the wallet's contact list (`GlassWallet.contacts()`,
// `requests()`), which hold what the app shows by name.

// The address a request or card pays, by its text; read once each.
const addresses = new Map();
function addressOf(parse, text) {
  if (!addresses.has(text)) addresses.set(text, Promise.resolve(parse(text)).then((request) => request.address, () => null));
  return addresses.get(text);
}

// `{ [address]: contact id }` for the addresses that belong to a contact:
// its card, the requests this wallet sent it, and the requests it sent this
// wallet that are still listed.
export async function contactAddresses(contacts, requested, parse) {
  const known = {};
  const add = async (text, id) => {
    const address = await addressOf(parse, text);
    if (address) known[address] = id;
  };
  await Promise.all([
    ...contacts.flatMap((c) => [add(c.card, c.id), ...c.requests.map((r) => add(r.request, c.id))]),
    ...requested.filter((r) => r.from !== null && r.from !== undefined).map((r) => add(r.request, r.from)),
  ]);
  return known;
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

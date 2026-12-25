//! A CLI wallet over the Glass Coins wallet SDK
//! ([`WalletService`](glass_wallet::WalletService)): every command opens the
//! keyfile, runs one SDK function and prints what it returned.
//!
//! ```text
//! wallet init                                  # create an account
//! wallet restore                               # restore it from the 12 words (stdin) and its backup
//! wallet address [--new｜--index N]             # show a payment request
//!   (a bech32m `scsv1…`/`tscsv1…`/`rscsv1…` string naming a receiving address and,
//!    with --courier configured, the courier to deliver to; --amount and
//!    --memo add those. --new issues a fresh diversified address; addresses
//!    are unlinkable, so give each payer its own)
//! wallet contact card [--rotate]               # print the public card, new with --rotate
//! wallet contact add <name> <card>             # add the owner of a public card
//! wallet contact list｜introductions            # contacts, and who asked to be one
//! wallet contact accept <address> <name>｜dismiss <address>
//! wallet contact share-card [on｜off]          # card with payments to non-contacts
//! wallet contact remove <contact>              # cancel the open requests to a contact, then remove it
//! wallet contact update [--contact N] [--courier URL｜--no-courier] [--new-card]
//! wallet request send <contact> [--amount N] [--memo TEXT]  # ask a contact to pay
//! wallet request cancel <contact> <hash>｜list [--all]｜dismiss <hash>
//! wallet mint --amount 10                       # bootstrap a balance (no bridge yet)
//! wallet pay --to <request> [amount] [courier｜file] ...
//!   (the whole sender side for every --to on one sigil: coins, publish,
//!    wait up to --timeout for the block, ratchet, deliver)
//! wallet create-coin --to <request> [--amount 3] # one coin, offline
//! wallet publish                                # sign and publish one sigil over every coin since the last ratchet
//! wallet ratchet                                # take up the publication once it lands
//! wallet update-ledger-state                    # move the trusted root up to the attested tip
//! wallet deliver <id｜code> [courier｜file｜-]    # hand a confirmed payment's proof over
//! wallet receive [proof｜file]                   # credit a proof, or pull this wallet's courier
//! wallet balance
//! wallet history                                # every payment sent and coin received
//! wallet mnemonic                               # the 12 backup words
//! wallet status                                 # query the publisher
//! wallet tip @handle 5                          # tip an X handle (its wallet, or escrow)
//! wallet tips                                   # escrowed tips, after syncing them
//! wallet tip-take-back @handle [--escrow E]     # sweep a waiting tip (or every one) back
//! wallet tip-forget @handle                     # drop the address kept for a handle whose key changed
//! wallet name login-url                         # where to sign in with X; its page shows:
//! wallet name register --code C --id I --service S [--replace]
//!                                               # bind the signed-in account, upload requests
//! wallet name top-up @handle                    # keep its payment requests topped up
//! wallet name status @handle                    # the name as the service holds it
//! wallet name tips @handle                      # tips waiting for the name
//! wallet name claim @handle                     # fetch earlier claims' payouts, claim the rest
//! ```
//!
//! Proofs come from `--vrpc` and `--archive`, which anyone can run. The root
//! each one verifies under is attested by the key `--validator` pins: from
//! the signature the serving node relays with the proof, else at
//! `--validator-url`, the one service holding that key.
//!
//! The account state (seed, balance, coins, the pending sigil) is persisted
//! to `--keyfile`, which a command holds locked while it runs. After a
//! command that changed it, the account is backed up, encrypted, at the
//! courier, from where `restore` brings it back from the words alone.

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use clap::{ArgAction, ArgMatches, Args, Subcommand};

use secp256k1::XOnlyPublicKey;

use glass_core::claim::withdrawal::{L1Network, script_of_address};
use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE, UNIQUENESS_WINDOW};
use glass_core::relations::AccountProver;
use glass_core::resource::id::MailboxId;
use glass_core::resource::value::Value;
use glass_morps::network::NetworkProver;
use glass_node::config::Config;
use glass_wallet::WithdrawalOutcome;
use glass_wallet::contacts::RequestState;
use glass_wallet::request::Chain;
use glass_wallet::service::{
    Binding, Delivered, Destination, Error, Incoming, LedgerStateAdvance, Origin, PayoutState,
    RatchetOutcome, Receipts, Recipient, TipChange, TipRoute, TipStatus,
};
use glass_wallet::storage::FileStorage;
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::withdrawal_tokens::{SignInProvider, TokenClaim};
use glass_wallet::{CoinCode, Direction, Network, Status, Transfer, WalletService};

#[derive(Args, Debug)]
pub struct WalletArgs {
    /// The shared `glass_coins.toml` config file (see the `config` module):
    /// the wallet reads the top level plus `[wallet]`, and derives its
    /// service endpoints from the `[publisher]`/`[vrpc]`/`[archive]`
    /// sections. CLI flags win; `glass_coins.toml` in the current directory
    /// is used when `--config` is not given.
    #[arg(long)]
    config: Option<PathBuf>,
    #[command(flatten)]
    network: NetworkArgs,
    /// Path to the wallet keyfile [default: .data/wallet.bin].
    #[arg(long)]
    keyfile: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

/// The services a wallet talks to, over what the config file says.
#[derive(Args, Debug, Default)]
pub struct NetworkArgs {
    /// Publisher REST endpoint [default: http://127.0.0.1:8080].
    #[arg(long)]
    publisher: Option<String>,
    /// vRPC REST endpoint: where proofs are fetched. It is untrusted; the
    /// root a proof verifies under is attested at `--validator-url`.
    #[arg(long)]
    vrpc: Option<String>,
    /// The validator's service key (hex, 49 bytes): signed roots are taken
    /// only under it, and under validator sequencing blocks and receipts
    /// verify under it. Defaults to `[validator] service_key`.
    #[arg(long)]
    validator: Option<String>,
    /// Validator REST endpoint: where the roots proofs verify under are
    /// attested.
    #[arg(long)]
    validator_url: Option<String>,
    /// The publisher's x-only pubkey (hex, 32 bytes): `publish` checks the
    /// publisher's receipt against it. Defaults to `[publisher] pubkey`.
    /// Required under L1 sequencing; under validator sequencing the
    /// validator is the publisher, so leave it unset.
    #[arg(long)]
    publisher_key: Option<String>,
    /// The uniqueness window `B`, overriding `uniqueness_window` in the config
    /// file. Only set this to talk to a network running a different `B`.
    #[arg(long)]
    uniqueness_window: Option<u32>,
    /// The maximum anchor age `A`, overriding `max_anchor_age` in the config
    /// file. Only set this to talk to a network running a different `A`.
    #[arg(long)]
    max_anchor_age: Option<u32>,
    /// The sequencing mode (`l1` or `validator`), overriding `sequencing` in
    /// the config file. Under `validator` the validator is the publisher, and
    /// `publish` checks receipts against `--validator`.
    #[arg(long)]
    sequencing: Option<String>,
    /// The network's DA txid marker (hex), overriding `marker` in the
    /// config file. It must match the node's marker for the wallet to
    /// verify the validator's signatures.
    #[arg(long)]
    marker: Option<String>,
    /// Archive REST endpoint. Optional fallback for proofs the vRPC has
    /// pruned: the archive serves the full history.
    #[arg(long)]
    archive: Option<String>,
    /// This wallet's courier: named in its payment requests, and where
    /// `receive` pulls from. Payments are delivered to the courier of the
    /// request they paid. The account's encrypted backup is kept there too.
    #[arg(long)]
    courier: Option<String>,
    /// The DA chain's block explorer (e.g. https://mutinynet.com): `history`
    /// links the transactions carrying the sigils.
    #[arg(long)]
    explorer: Option<String>,
    /// Where `withdraw` withdraws: the bridge's REST endpoint. It takes
    /// Bitcoin withdrawal claims, and its status names the bridge's key,
    /// which acknowledgements are checked against, and the Lightning payout
    /// service Lightning is paid through. Defaults to `[bridge] addr`.
    #[arg(long)]
    withdraw: Option<String>,
    /// The names service's base URL, where `tip` looks X handles up.
    /// Defaults to `[wallet] names`, else `[faucet] url` + `/names` when
    /// `[names]` is enabled.
    #[arg(long)]
    names: Option<String>,
}

impl NetworkArgs {
    /// The network: each flag, else the config file (endpoints derive from
    /// the service sections; see the `config` module), else the built-in
    /// default.
    pub fn network(self, file: &Config) -> anyhow::Result<Network> {
        let courier = self.courier.or(file.wallet_courier());
        let network = Network {
            publisher: self
                .publisher
                .or(file.wallet_publisher())
                .unwrap_or_else(|| "http://127.0.0.1:8080".into()),
            vrpc: self.vrpc.or(file.wallet_vrpc()),
            archive: self.archive.or(file.wallet_archive()),
            backup: courier.clone(),
            courier,
            chain: match file.da.as_deref() {
                Some("bitcoin") => Chain::Main,
                Some("mutinynet" | "regtest") => Chain::Test,
                _ => Chain::Local,
            },
            validator: self
                .validator
                .or(file.validator.service_key.clone())
                .map(|key| parse_validator(&key))
                .transpose()?,
            publisher_key: self
                .publisher_key
                .or(file.publisher.pubkey.clone())
                .map(|key| parse_key("--publisher-key", &key))
                .transpose()?,
            validator_url: self.validator_url.or(file.wallet_validator()),
            consensus: Consensus::new(
                self.max_anchor_age
                    .or(file.max_anchor_age)
                    .unwrap_or(MAX_ANCHOR_AGE),
                self.uniqueness_window
                    .or(file.uniqueness_window)
                    .unwrap_or(UNIQUENESS_WINDOW),
            )
            .with_sequencing(match self.sequencing.or(file.sequencing.clone()) {
                Some(name) => name.parse().map_err(|e: String| anyhow::anyhow!(e))?,
                None => glass_core::parameters::Sequencing::L1,
            })
            .with_nonce(file.nonce()?)
            .with_proof_system(file.proof_system()?),
            marker: self.marker.or(file.marker.clone()).unwrap_or_default(),
            unbound_for_testing: false,
            explorer: self.explorer.or(file.wallet.explorer.clone()),
            withdraw: self.withdraw.or(file.wallet_withdraw()),
            names: self.names.or(file.wallet_names()),
        };
        network.refuse_test_key().map_err(anyhow::Error::msg)?;
        Ok(network)
    }
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Create a new account and store it.
    ///
    /// The account's ID commits to a ledger accumulator (the spec's
    /// `(seed, ledgerAccumulator)`), which fixes both its identity and its
    /// genesis key. That accumulator is a *creation lower bound*, not a
    /// freshness requirement, so this never needs connectivity: it uses the
    /// vRPC's current root when one is configured and attested, else the
    /// ledger's genesis root. Binding a later root only shortens the
    /// lifetime-uniqueness range a first spend has to prove.
    Init,
    /// Restore an account from its 12 backup words, read from stdin, and
    /// its encrypted backup at the courier.
    Restore,
    /// Print a payment request for a receiving address.
    Address {
        /// Issue a *fresh* diversified address instead of printing the first
        /// one. Hand a different address to every payer: they are mutually
        /// unlinkable, so no payer can tell which others were paid to the same
        /// account.
        #[arg(long)]
        new: bool,
        /// Print the address at this blind index (already-issued indices only).
        #[arg(long, conflicts_with = "new")]
        index: Option<u32>,
        /// Ask for this amount.
        #[arg(long)]
        amount: Option<u64>,
        /// A note for the payer.
        #[arg(long)]
        memo: Option<String>,
    },
    /// Print the account balance.
    Balance,
    /// Credit the balance out of thin air (bootstrap — no bridge yet).
    Mint {
        #[arg(long)]
        amount: u64,
    },
    /// Credit the network's genesis deposit, the config's `[genesis_deposit]`,
    /// to the account it pays: how a network that refuses `mint` (MORPS's)
    /// is funded.
    Deposit,
    /// Pay every `--to` on one sigil: make the coins, publish, wait for the
    /// block, ratchet, and deliver each proof.
    ///
    /// Each `--to` is a payment request for this chain (a bare address is
    /// refused), followed by up to two values, told apart by their form: an amount
    /// (digits; required when the request names none, and equal to it when
    /// it does), and where the proof goes — a courier (`http(s)://…`; the
    /// request's own by default), a file to hand over yourself, or stdout
    /// (`-`, for one `--to` at most; the rest of the output then goes to
    /// stderr). Everything is checked before any coin is made. A sigil not on
    /// the ledger by `--timeout` stays published: `ratchet` then `deliver`
    /// finish it. The next `pay` ratchets it too, but redelivers only proofs
    /// bound for a courier; a file or stdout needs `deliver <id> <file|->`.
    Pay {
        /// `<request|address> [amount] [courier|file|-]`, repeatable.
        #[arg(long = "to", num_args = 1..=3, action = ArgAction::Append, required = true)]
        to: Vec<String>,
        /// Seconds to wait for the sigil's block.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Tell a payee that is a contact who paid: its proof is
        /// authenticated under the card given to that contact. Anonymous
        /// without it.
        #[arg(long)]
        tell: bool,
    },
    /// Contacts: people whose cards this wallet holds, and who hold its own.
    Contact {
        #[command(subcommand)]
        command: ContactCommand,
    },
    /// Payment requests between contacts.
    Request {
        #[command(subcommand)]
        command: RequestCommand,
    },
    /// Make one coin for a payee, offline: the spec's Send. The coin is not
    /// transferable until `publish` and `ratchet` have run; any number of
    /// coins can be made first and published together. Refused while a
    /// publication awaits its ratchet.
    CreateCoin {
        /// The payee's payment request; a bare address is refused.
        #[arg(long)]
        to: String,
        /// Required unless the request names an amount.
        #[arg(long)]
        amount: Option<u64>,
    },
    /// Prove the next key unspent over its lifetime, sign one sigil over
    /// every coin made since the last `ratchet`, and submit it. A sigil still
    /// pending from an earlier attempt is resent unchanged, or — once its
    /// anchor has gone stale — proven dead and signed afresh.
    Publish,
    /// Take up the pending sigil's publication once it lands: the spec's
    /// Ratchet. The account anchors at the publication's root, and the
    /// payments it finalised are confirmed, ready for `deliver`.
    Ratchet,
    /// Catch the account up to the vRPC's root, as the validator attests it:
    /// Exclude steps from its anchor.
    UpdateLedgerState,
    /// Hand a payment's recipient-sealed coin handoff over: to a courier
    /// (`http(s)://…`), into a file, or to stdout (`-`). Without a
    /// destination, to the courier its request named.
    Deliver {
        /// The payment's history id, or its coin code.
        payment: String,
        destination: Option<String>,
    },
    /// Withdraw to an L1 address, or pay a Lightning address or BOLT11
    /// invoice (amountless, or naming exactly `--amount`) through the payout
    /// service. Lightning is an ordinary payment to the service's standing
    /// request, with the payout's instructions sealed with the coin, which
    /// it pays on, or pays back if Lightning fails. Otherwise:
    /// pay a coin to a commitment to its destination,
    /// script, publish, and hand the bridge the claim — the coin's handoff
    /// and the opening — as soon as the receipt is held. The bridge completes
    /// the proof once the sigil lands and records the payout once the block
    /// has its depth, using the configured payout backend. The destination
    /// and amount are checked against the bridge's policy before the coin
    /// is made. `withdrawals` shows where each claim stands.
    Withdraw {
        /// A Bitcoin address of the DA chain's network, a `scriptPubKey`
        /// as hex, a Lightning address, or a BOLT11 Lightning invoice,
        /// amountless or naming exactly `--amount`.
        #[arg(long)]
        to: String,
        /// Sats. For Lightning, the payout service quotes a routing fee
        /// cap the coin funds besides: an invoice naming an amount receives
        /// it and the cap is added to the debit; for a Lightning address or
        /// an amountless invoice this is the whole budget, the cap taken
        /// out of it. The cap's unused whole sats come back once the
        /// payment settles.
        #[arg(long)]
        amount: u64,
        /// Seconds to wait for the sigil's block.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// A withdrawal token (hex), which a bridge with a post gate needs
        /// for each new withdrawal: `withdrawal-tokens` gets them.
        #[arg(long)]
        token: Option<String>,
        /// Withdraw to an address or script this wallet has already
        /// withdrawn to. Refused without this flag: payouts are public on
        /// L1, and two to one script are linked there.
        #[arg(long)]
        reuse_script: bool,
        /// A name for this withdrawal, for a Lightning destination: run again
        /// with the same name (after a crash, say), it pays nothing more if
        /// the first run paid.
        #[arg(long)]
        intent: Option<String>,
    },
    /// Show what a post on X must say to unlock withdrawals at a bridge with
    /// a post gate: this wallet's code and the text the bridge requires. At
    /// a bridge that wants a sign-in, also where to sign in: open the
    /// address in a browser, then copy the pass out of the address it
    /// returns to (`#withdraw=pass&…&pass=<hex>`).
    WithdrawalCode {
        /// The withdrawal, by its payment's history id, whose bridge's gate
        /// to show: the one a replacement token for its claim comes from.
        /// Without it, the gate of the bridge `--withdraw` names.
        #[arg(long)]
        payment: Option<u64>,
    },
    /// Claim a post on X for the bridge's withdrawal tokens and print them,
    /// one a line, each good for one `withdraw --token`. The post must carry
    /// what `withdrawal-code` shows. Asking again prints the same tokens,
    /// spent ones included. A bridge that wants a sign-in takes `--pass`,
    /// with the post for an X account where it also wants one, and alone
    /// for a GitHub account.
    WithdrawalTokens {
        /// The post's address: `https://x.com/<handle>/status/<number>`.
        #[arg(required_unless_present = "pass")]
        post: Option<String>,
        /// The sign-in pass (hex), good for ten minutes after signing in at
        /// the address `withdrawal-code` shows.
        #[arg(long)]
        pass: Option<String>,
        /// The withdrawal, by its payment's history id, a replacement token
        /// is for (`withdrawals --token <hex> --payment <id>`): the post is
        /// claimed at the bridge that withdrawal was made at, whose tokens
        /// are the only ones its claim is taken with. Without it, at the
        /// bridge `--withdraw` names, for new withdrawals.
        #[arg(long)]
        payment: Option<u64>,
    },
    /// List every withdrawal and ask the bridge where each claim stands; a
    /// withdrawal whose claim never reached the bridge, or that the bridge
    /// no longer holds, is claimed now. Each
    /// is asked after and claimed at the bridge it was made at, so this
    /// needs no `--withdraw`.
    Withdrawals {
        /// A withdrawal token (hex) for a withdrawal the bridge has not
        /// acknowledged, replacing the one it was made with: for a claim a
        /// gated bridge refused because its token was spent or not its own.
        /// The coin is already made, so this is how it gets claimed;
        /// `withdraw --token` would make another coin. Get it with
        /// `withdrawal-tokens <post> --payment <id>`, so it is of that
        /// withdrawal's bridge: the wallet cannot tell which bridge a token
        /// is of, and one of another bridge is only refused. The token is
        /// not used, and kept unspent, unless that bridge still reports the
        /// key the withdrawal was made under.
        #[arg(long)]
        token: Option<String>,
        /// The withdrawal `--token` is for, by its payment's history id.
        /// Without it the token goes to the oldest unacknowledged one, and
        /// is refused, before any claim, while unacknowledged withdrawals
        /// are at more than one bridge, or that one's is not the bridge
        /// `--withdraw` names (or none is named).
        #[arg(long, requires = "token")]
        payment: Option<u64>,
    },
    /// Receive a coin from a sealed handoff string or file, or, without
    /// one, from this wallet's courier mailboxes.
    ///
    /// The proof's anchor — the sender's — is checked to be a root
    /// `--validator` signed, or one such a root extends; this wallet moves
    /// its own ledger state up to that root, places the coin's time in its
    /// history, and credits the coin.
    ///
    /// A courier that limits how much one address pulls is waited out, 4 s
    /// at a time, until every courier has been pulled to its last mailbox,
    /// or three waits in a row move none on; what was credited is printed
    /// as it comes. "nothing new at the courier" means every mailbox was
    /// checked; an incomplete pull says so.
    Receive { proof: Option<String> },
    /// List every payment sent and coin received.
    History,
    /// Print the 12 backup words the wallet's keys derive from.
    Mnemonic,
    /// Query the publisher's status.
    Status,
    /// Tip an X account: to its wallet when one has registered the handle at
    /// the names service (`--names`) and has an address left for this
    /// wallet, else into an escrow account of this wallet's, one per tip,
    /// that the service holds — handed over once the payment is reported,
    /// if the tip is final by then, else by `tips` once it is — until the
    /// handle's owner claims it, signing in with X or from the wallet
    /// registered for the handle. A tip in escrow can be taken back (`tip-take-back`) until
    /// it is claimed, and is taken back by `tips` once past its expiry.
    Tip {
        /// The handle, with or without `@`.
        handle: String,
        amount: u64,
        /// Seconds to wait for the sigil's block.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Bring the escrowed tips up to date (hand the service each tip that
    /// is final, with its coin proof, see which were claimed, take back
    /// those past their expiry) and list them.
    Tips {
        /// Seconds to wait for a take-back's block.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Take back a tip to a handle still in escrow, once final: sweep it
    /// back to this wallet and credit it. `--escrow` names the one tip (its
    /// escrow, as `tips` lists it); without it, every tip to the handle
    /// still in escrow is taken back.
    TipTakeBack {
        handle: String,
        /// The tip's escrow address, hex, as `tips` lists it.
        #[arg(long)]
        escrow: Option<String>,
        /// Seconds to wait for the sweep's block.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Forget the address kept for a registered handle: a tip to a handle
    /// pays the bundle its first lookup gave this wallet, again and again,
    /// and refuses when the service names another key for it since. Once
    /// you trust the new key, forget the old address and tip again.
    TipForget { handle: String },
    /// This wallet's names at the names service: X accounts each bound to
    /// the wallet's name key for that account, and the tips waiting for
    /// them.
    Name {
        #[command(subcommand)]
        command: NameCommand,
    },
}

#[derive(Subcommand, Debug)]
enum NameCommand {
    /// Print the address to open in a browser to sign in with X. It names
    /// no key: the sign-in ends at a page of the names service's own that
    /// shows the command to run next, `name register --code --id --service`,
    /// with a one-time code, the account's numeric X id and the service
    /// that issued the code.
    LoginUrl,
    /// Bind the account a sign-in's code names to this wallet's name key
    /// for that account, then upload payment requests on fresh addresses,
    /// signed by that key, for senders to be handed one each. The code is
    /// sent only to the service that issued it: when `--service` is not the
    /// names service configured now (`[wallet] names`, `--names`), nothing
    /// is sent.
    Register {
        /// The one-time code the sign-in ended with (ten minutes).
        #[arg(long)]
        code: String,
        /// The account's numeric X id the sign-in ended with (`id=`): the
        /// wallet derives the account's name key from it. The service
        /// refuses an id that is not the code's account.
        #[arg(long)]
        id: String,
        /// The names service that issued the code, as the sign-in's page
        /// names it (its origin, or any address under it).
        #[arg(long)]
        service: String,
        /// Replace the key the account is bound to, dropping its requests.
        #[arg(long)]
        replace: bool,
    },
    /// Top the name's payment requests up to the service's maximum.
    TopUp { handle: String },
    /// For each X account this wallet's keyfile records handing the names
    /// service addresses for, and each account a handle given here names
    /// when this wallet holds it, take up the highest address its uploads
    /// for that account named, from the hint the service keeps for the
    /// account's name key, pull from each courier those uploads named,
    /// then collect every payout the service keeps for that key, whatever
    /// handle its tip was claimed under: what a wallet restored from a
    /// keyfile or backup saved before an upload or a claim runs, so that it
    /// receives tips paid to those addresses and the payouts of its claims.
    /// An account the keyfile records is recovered whoever holds its handle
    /// now: those payments are this wallet's. A handle given that another
    /// wallet holds, or none, is passed over, saying so. A courier that
    /// cannot be read or a payout not credited fails the command, after
    /// the rest are tried. `restore` runs this by itself, and only warns.
    Recover {
        /// X handles this wallet linked since the keyfile or backup was
        /// saved; the accounts the keyfile records need none.
        handles: Vec<String>,
    },
    /// The name as the service holds it: its X id and unused requests.
    Status { handle: String },
    /// The tips the service holds in escrow for the name, and the payouts
    /// of this wallet's claims it still keeps.
    Tips { handle: String },
    /// Fetch and credit the payouts of this wallet's earlier claims, then
    /// claim every tip waiting for the name. The service sweeps each to a
    /// fresh address of this wallet's and keeps the payout for this wallet
    /// until it is credited: run `name claim` again to collect one still
    /// arriving. A payout not credited or a tip not claimed fails the
    /// command, after the rest are tried and the balance printed.
    Claim { handle: String },
}

#[derive(Subcommand, Debug)]
enum ContactCommand {
    /// Print the public card, a request for any amount that people who have
    /// not met this wallet can introduce themselves to.
    Card {
        /// Move the public card to a fresh address; cards shared before go
        /// stale.
        #[arg(long)]
        rotate: bool,
    },
    /// Add the owner of a public card as a contact: issue a card for them.
    /// Nothing is sent: they can be paid at once, and learn of this wallet
    /// when it asks them for a payment (`request send`), which they see as an
    /// introduction. They are pending until they accept.
    Add { name: String, card: String },
    /// List the contacts and the card to pay each.
    List,
    /// Pull the courier and list the introductions waiting for a decision.
    Introductions,
    /// Accept the introduction from a card's mailbox (hex, from
    /// `introductions`) as a contact; the requests it carried are then listed
    /// by `request list` as the contact's, to pay or dismiss.
    Accept { mailbox: String, name: String },
    /// Dismiss the introduction from a card's mailbox, with the requests it
    /// carried, named by the hashes `introductions` lists for it (none for
    /// an introduction with no request). Refused, deleting nothing, if it
    /// carries any other: list it again and decide.
    Dismiss {
        mailbox: String,
        requests: Vec<String>,
    },
    /// Tell a contact, or every contact, which courier this wallet's cards
    /// for them name: `--courier`, none with `--no-courier`, else the
    /// wallet's configured courier. The card is kept, unless `--new-card`
    /// gives the contact a fresh one, for instance after a key leak.
    Update {
        /// One contact, by its number in `list`; every contact by default.
        #[arg(long)]
        contact: Option<u32>,
        /// The courier this wallet's cards for them now name.
        #[arg(long, conflicts_with_all = ["no_courier", "new_card"])]
        courier: Option<String>,
        /// Name no courier.
        #[arg(long, conflicts_with = "new_card")]
        no_courier: bool,
        /// A fresh card for the contact, for instance after a key leak.
        #[arg(long, requires = "contact")]
        new_card: bool,
    },
    /// Change the name of a contact.
    Rename { contact: u32, name: String },
    /// Remove a contact, by its number in `list`. The open requests sent to
    /// them are cancelled first, which tells them, and are printed; if one
    /// cannot be cancelled, the contact is not removed (run it again). A
    /// contact that has not accepted, or names no courier, cannot be told:
    /// those requests are forgotten and may still be paid. They are not
    /// told of the removal. A payment to an address they were given still
    /// arrives, without their name; the requests they sent stay in `request
    /// list --all`, from "a removed contact", the open ones dismissed without
    /// a decline.
    Remove { contact: u32 },
    /// Show, or turn on or off, attaching a card to payments to payees that
    /// are no contact, so that they can add this wallet as a contact (off by
    /// default). A received payment's card is listed by `history`; add it
    /// with `contact add`.
    ShareCard {
        #[arg(value_parser = clap::builder::BoolishValueParser::new())]
        on: Option<bool>,
    },
}

#[derive(Subcommand, Debug)]
enum RequestCommand {
    /// Ask a contact to pay: a signed request on a fresh address, sent
    /// authenticated (to a pending contact, in an introduction to its public
    /// card, which cannot be taken back).
    Send {
        contact: u32,
        #[arg(long)]
        amount: Option<u64>,
        #[arg(long)]
        memo: Option<String>,
    },
    /// Take back a request sent to a contact, by its request hash (hex, as
    /// `send` printed it).
    Cancel { contact: u32, hash: String },
    /// Pull the courier and list the requests contacts sent, with their
    /// hash and the contact's name, and the requests sent to contacts, each
    /// with how it stands: open, paid, declined, cancelled or dismissed.
    /// Only open ones unless `--all`, which also lists the requests
    /// introductions carried that this wallet paid, kept once their
    /// introduction was dismissed as settled.
    List {
        /// Include requests that are paid, declined, cancelled or dismissed.
        #[arg(long)]
        all: bool,
    },
    /// Pull the courier and dismiss a request by its hash: it is not offered
    /// again, even if posted again, and the contact that sent it is told it
    /// was declined.
    Dismiss { hash: String },
}

/// Run a wallet command. `matches` are the wallet subcommand's own: `pay`
/// reads each `--to` group from them, since the derived `to` is flattened.
pub fn run(args: WalletArgs, matches: &ArgMatches) -> anyhow::Result<()> {
    let to_groups = matches
        .subcommand_matches("pay")
        .and_then(|pay| pay.get_occurrences::<String>("to"))
        .map(|groups| groups.map(|group| group.cloned().collect()).collect())
        .unwrap_or_default();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run_async(args, to_groups))
}

async fn run_async(args: WalletArgs, to_groups: Vec<Vec<String>>) -> anyhow::Result<()> {
    let WalletArgs {
        config,
        network,
        keyfile,
        command,
    } = args;
    let file = Config::load(config.as_deref())?;
    let network = network.network(&file)?;
    let prover = NetworkProver::new(&network.consensus, file.morps_keys()?.as_deref())?;
    let genesis_deposit = file.genesis_deposit()?;
    let withdrawal_network = withdrawal_network(file.da.as_deref(), network.chain);
    let keyfile = keyfile
        .or(file.wallet.keyfile)
        .unwrap_or_else(|| PathBuf::from(".data/wallet.bin"));

    if let Commands::Status = command {
        let status = WalletService::publisher_status(&network, ReqwestTransport::shared()).await?;
        println!("publisher status");
        println!("  consensus version: {}", status.consensus_version);
        println!("  pending:           {}", status.pending);
        println!("  uniqueness window: {}", status.uniqueness_window);
        println!("  max anchor age:    {}", status.max_anchor_age);
        println!("  sequencing:        {}", status.sequencing);
        return Ok(());
    }
    let storage = Box::new(FileStorage::open(&keyfile)?);
    let mut wallet = match command {
        Commands::Init => init(network, storage, &keyfile, prover).await?,
        Commands::Restore => restore(network, storage, &keyfile, prover).await?,
        _ => {
            WalletService::open_with_prover(network, ReqwestTransport::shared(), storage, prover)
                .await?
        }
    };
    let done = match command {
        Commands::Init | Commands::Restore => Ok(()),
        Commands::Status => unreachable!("handled above"),
        Commands::Address {
            new,
            index,
            amount,
            memo,
        } => address(&mut wallet, new, index, amount, memo).await,
        Commands::Balance => {
            println!("{}", wallet.balance().0);
            Ok(())
        }
        Commands::Mint { amount } => {
            let balance = wallet.mint(Value(amount)).await?;
            println!("minted {amount}; balance is now {}", balance.0);
            Ok(())
        }
        Commands::Deposit => {
            let deposit = genesis_deposit.context("the config names no [genesis_deposit]")?;
            let balance = wallet.receive_genesis_deposit(&deposit).await?;
            println!("credited the genesis deposit; balance is now {}", balance.0);
            Ok(())
        }
        Commands::Pay { timeout, tell, .. } => pay(&mut wallet, to_groups, timeout, tell).await,
        Commands::Contact { command } => contact(&mut wallet, command).await,
        Commands::Request { command } => request(&mut wallet, command).await,
        Commands::CreateCoin { to, amount } => create_coin(&mut wallet, &to, amount).await,
        Commands::Publish => publish(&mut wallet).await,
        Commands::Ratchet => ratchet(&mut wallet).await,
        Commands::UpdateLedgerState => {
            match wallet.update_ledger_state().await? {
                LedgerStateAdvance::Unchanged => println!("ledger state unchanged"),
                LedgerStateAdvance::Advanced { to, via } => println!(
                    "ledger state advanced to root {} (consistency via {via})",
                    hex::encode(to.digest())
                ),
            }
            Ok(())
        }
        Commands::Deliver {
            payment,
            destination,
        } => deliver(&mut wallet, &payment, destination.as_deref()).await,
        Commands::Receive { proof } => receive(&mut wallet, proof.as_deref()).await,
        Commands::Withdraw {
            to,
            amount,
            timeout,
            token,
            reuse_script,
            intent,
        } => {
            let token = token
                .map(|token| hex::decode(token).context("--token is not hex"))
                .transpose()?;
            withdraw(
                &mut wallet,
                &to,
                amount,
                timeout,
                token,
                reuse_script,
                intent.as_deref(),
                withdrawal_network,
            )
            .await
        }
        Commands::WithdrawalCode { payment } => {
            match withdrawal_gate(&wallet, payment).await? {
                Some(gate) => {
                    for line in withdrawal_steps(&wallet, &gate, payment) {
                        println!("{line}");
                    }
                }
                None => println!("{}", no_gate(payment)),
            }
            Ok(())
        }
        Commands::WithdrawalTokens {
            post,
            pass,
            payment,
        } => {
            let claim = TokenClaim {
                post: post.as_deref(),
                pass: pass.as_deref(),
            };
            for token in withdrawal_tokens(&wallet, claim, payment).await? {
                println!("{}", hex::encode(token));
            }
            Ok(())
        }
        Commands::Withdrawals { token, payment } => {
            let token = token
                .map(|token| hex::decode(token).context("--token is not hex"))
                .transpose()?;
            withdrawals(&mut wallet, token, payment).await
        }
        Commands::History => {
            history(&wallet);
            Ok(())
        }
        Commands::Tip {
            handle,
            amount,
            timeout,
        } => tip(&mut wallet, &handle, amount, timeout).await,
        Commands::Tips { timeout } => tips(&mut wallet, timeout).await,
        Commands::TipTakeBack {
            handle,
            escrow,
            timeout,
        } => {
            let escrow = escrow
                .map(|hex| {
                    hex::decode(hex.trim())
                        .ok()
                        .and_then(|b| <[u8; 32]>::try_from(b).ok())
                        .map(glass_core::resource::id::Address)
                        .ok_or_else(|| {
                            anyhow::anyhow!("--escrow is an escrow address: 64 hex digits")
                        })
                })
                .transpose()?;
            let taken = wallet
                .take_back(
                    &handle,
                    escrow,
                    Duration::from_secs(timeout),
                    tokio::time::sleep,
                )
                .await?;
            for taken in taken {
                println!(
                    "took back {} from @{}'s escrow {}{}",
                    taken.amount.0,
                    taken.handle,
                    hex::encode(taken.escrow.to_bytes()),
                    if taken.credited {
                        "; credited"
                    } else {
                        "; not landed yet: `tips` credits it once it has"
                    }
                );
            }
            Ok(())
        }
        Commands::TipForget { handle } => {
            let forgot = wallet.forget_handle(&handle).await?;
            // As the wallet read it: `@carol` is printed `@carol`.
            let handle = glass_wallet::names::normalise_handle(&handle).unwrap_or(handle);
            if forgot {
                println!("forgot the address kept for @{handle}: the next tip looks it up afresh");
            } else {
                println!("no address was kept for @{handle}");
            }
            Ok(())
        }
        Commands::Name { command } => name(&mut wallet, command).await,
        Commands::Mnemonic => match wallet.wallet().mnemonic() {
            Some(mnemonic) => {
                println!("{mnemonic}");
                Ok(())
            }
            None => Err(anyhow::anyhow!(
                "this wallet was built from a raw seed and has no mnemonic"
            )),
        },
    };
    if let Err(e) = wallet.back_up().await {
        eprintln!("warning: the wallet's backup was not updated: {e}");
    }
    done
}

async fn tip(
    wallet: &mut WalletService<NetworkProver>,
    handle: &str,
    amount: u64,
    timeout: u64,
) -> anyhow::Result<()> {
    let tipped = wallet
        .tip(
            handle,
            Value(amount),
            // Nothing was shown before: where it went is printed after.
            None,
            Duration::from_secs(timeout),
            tokio::time::sleep,
        )
        .await
        .map_err(|e| match e {
            Error::NameKeyChanged { handle } => anyhow::anyhow!(
                "@{handle}'s key changed since this wallet last paid it: the names service now \
                 names another wallet for the handle. Check with them; `tip-forget @{handle}` \
                 then tips the new one"
            ),
            e => e.into(),
        })?;
    match &tipped.route {
        TipRoute::Registered {
            user_id,
            key,
            address,
            ..
        } => {
            println!(
                "tipped @{} {amount}: their wallet (X id {user_id}, name key {}) at {}",
                tipped.handle,
                hex::encode(key.to_bytes()),
                hex::encode(address.to_bytes()),
            );
        }
        TipRoute::Escrow {
            address, exhausted, ..
        } => {
            let why = if *exhausted {
                "has a wallet but no address free for this one, and its wallet can claim it"
            } else {
                "has no wallet yet, and can claim it once they sign in"
            };
            println!(
                "tipped @{} {amount} into escrow {}: @{} {why}; until then `tip-take-back @{}` \
                 takes it back",
                tipped.handle,
                hex::encode(address.to_bytes()),
                tipped.handle,
                tipped.handle
            );
        }
    }
    for (id, delivered) in &tipped.paid.deliveries {
        if let Err(e) = delivered {
            eprintln!("payment {id}: delivery failed ({e}); `deliver {id}` to retry");
        }
    }
    if tipped.paid.ratcheted.is_none() {
        println!("published, not on the ledger after {timeout}s: run `ratchet` once it lands");
    }
    println!("  balance:   {}", wallet.balance().0);
    // Handed over only now, everything about the payment printed: `tip`
    // returns as soon as the payment does, so a command stopped here has
    // reported the tip, and `tips` hands it over.
    if let TipRoute::Escrow { address, .. } = tipped.route
        && let Err(e) = wallet.hand_over_tip(address).await
    {
        // Not final yet is the wallet's own reason, not the service's.
        let why = match e {
            Error::BadNameRequest(why) => why.to_owned(),
            e => e.to_string(),
        };
        eprintln!("the escrow is not with the names service yet ({why}); `tips` hands it over");
    }
    Ok(())
}

/// `tips`: bring the escrowed tips up to date ([`WalletService::refresh_tips`])
/// and list them. A tip that could not be (a hand-over, take-back or
/// refund that failed) is said so and the rest are still listed; the
/// command then fails, since running it again retries that tip.
async fn tips(wallet: &mut WalletService<NetworkProver>, timeout: u64) -> anyhow::Result<()> {
    let mut failed = None;
    for change in wallet
        .refresh_tips(Duration::from_secs(timeout), tokio::time::sleep)
        .await
    {
        match change {
            TipChange::Uploaded { handle, .. } => {
                println!("handed the names service the escrow for @{handle}")
            }
            TipChange::Spent { handle, .. } => println!(
                "your tip to @{handle} was claimed, or taken back by another copy of this wallet"
            ),
            TipChange::TakenBack(taken) => println!(
                "took back {} from @{}'s escrow{}",
                taken.amount.0,
                taken.handle,
                if taken.expired { " (expired)" } else { "" }
            ),
            // Not retried by running again: the escrow waits, its secret
            // sent nowhere, for that names service to be configured again,
            // or for a take-back.
            TipChange::OtherService {
                handle, escrowed, ..
            } => eprintln!(
                "tip to @{handle}: escrowed with the names service at {escrowed}, not the one \
                 configured now, so nothing was sent; configure that one again ([wallet] names) \
                 to hand it over, or `tip-take-back @{handle}`"
            ),
            TipChange::Failed { handle, error, .. } => {
                eprintln!("tip to @{handle}: {error}; tried again next time");
                failed.get_or_insert_with(|| anyhow::anyhow!("tip to @{handle}: {error}"));
            }
        }
    }
    let tips = wallet.tips();
    if tips.is_empty() {
        println!("no escrowed tips");
    }
    for tip in tips {
        let status = match tip.status {
            TipStatus::Landing => "landing (not with the names service yet)",
            TipStatus::Waiting => "waiting",
            TipStatus::Spent => "claimed, or taken back elsewhere",
            TipStatus::TakenBack => "taken back",
            TipStatus::Refunded => "expired, refunded",
        };
        print!(
            "{:>4}  @{:<15} {:>10}  {status}",
            tip.payment, tip.handle, tip.amount.0
        );
        if let Some(service) = &tip.other_service {
            print!("  (escrowed with {service}, not the names service configured now)");
        }
        match (tip.timestamp, tip.expires_at) {
            (Some(at), Some(expires)) => print!("  (sent {at}, taken back at {expires})"),
            (Some(at), None) => print!("  (sent {at})"),
            _ => {}
        }
        println!("  escrow {}", hex::encode(tip.escrow.to_bytes()));
    }
    match failed {
        Some(e) => Err(e.context("run `tips` again")),
        None => Ok(()),
    }
}

async fn name(
    wallet: &mut WalletService<NetworkProver>,
    command: NameCommand,
) -> anyhow::Result<()> {
    match command {
        NameCommand::LoginUrl => {
            println!("{}", wallet.cli_name_login_url().await?);
            println!(
                "open it in a browser and sign in with X: the page it ends at shows the command \
                 to run next, `glass wallet name register --code <code> --id <id> --service \
                 <origin>`, with the wallet options this command ran with"
            );
        }
        NameCommand::Register {
            code,
            id,
            service,
            replace,
        } => {
            // The code goes only to the service that issued it: compared
            // before anything is sent, as origins.
            let issued = glass_wallet::names::service_origin(&service).ok_or_else(|| {
                anyhow::anyhow!(
                    "--service {service} is not a names service's address: pass the one the \
                     sign-in's page shows; nothing was sent"
                )
            })?;
            let configured = wallet.names_origin();
            if configured.as_deref() != Some(issued.as_str()) {
                anyhow::bail!(
                    "the sign-in's code was issued by the names service at {issued}, not the one \
                     configured ({}): nothing was sent; configure that service ([wallet] names, \
                     --names) and run this again, or sign in again with `name login-url`",
                    configured.as_deref().unwrap_or("none")
                );
            }
            let registration =
                wallet
                    .register_name(&code, &id, replace)
                    .await
                    .map_err(|e| match e {
                        Error::Names(glass_wallet::names::ClientError::Refused {
                            status: 409,
                            error,
                        }) if error == "account" => anyhow::anyhow!(
                            "the sign-in's code is for another X account than --id {id}: use the \
                         `id=` the same sign-in ended with"
                        ),
                        Error::Names(glass_wallet::names::ClientError::Refused {
                            status: 409,
                            ..
                        }) => anyhow::anyhow!(
                            "the account is bound to another wallet's key; `--replace` to bind it \
                         to this one instead"
                        ),
                        e => e.into(),
                    })?;
            println!("{} @{}", registration.outcome, registration.account.handle);
            let status = wallet.names_status().await?;
            let account = wallet
                .top_up_bundles(&registration.account.handle, &id, status.max_bundles)
                .await?;
            print_account(&account);
        }
        NameCommand::TopUp { handle } => {
            let account = own_account(wallet, &handle).await?;
            let status = wallet.names_status().await?;
            print_account(
                &wallet
                    .top_up_bundles(&handle, &account, status.max_bundles)
                    .await?,
            );
        }
        NameCommand::Recover { handles } => recover(wallet, &handles).await?,
        NameCommand::Status { handle } => {
            let account = own_account(wallet, &handle).await?;
            print_account(&wallet.name_account(&handle, &account).await?)
        }
        NameCommand::Tips { handle } => {
            let account = own_account(wallet, &handle).await?;
            let tips = wallet.waiting_tips(&handle, &account).await?;
            if tips.is_empty() {
                println!("no tips held for this name");
            }
            for tip in tips {
                println!(
                    "{}  {:>10}  {:?}  tipped {}  expires {}",
                    tip.escrow, tip.amount, tip.state, tip.tipped_at, tip.expires_at
                );
                if let Some(payout) = tip.payout {
                    println!(
                        "    payout to {}: {}",
                        payout.to,
                        if payout.handoff.is_some() {
                            "ready to collect (`name claim`)"
                        } else {
                            "not signed yet"
                        }
                    );
                }
            }
        }
        NameCommand::Claim { handle } => {
            let account = own_account(wallet, &handle).await?;
            let claims = wallet.claim_tips(&handle, &account).await?;
            // Everything is tried and said; a payout not credited or a tip
            // not claimed then fails the command, which run again retries
            // them.
            let mut failed = print_payouts(&claims.payouts).err();
            if claims.attempts.is_empty() {
                println!("no tips waiting");
            }
            for attempt in claims.attempts {
                match attempt.result {
                    Ok(claimed) => println!(
                        "claimed {} from {}: `name claim` again collects it once it lands",
                        claimed.amount, attempt.escrow
                    ),
                    Err(e) => {
                        eprintln!("could not claim {}: {e}", attempt.escrow);
                        failed.get_or_insert_with(|| {
                            anyhow::anyhow!("could not claim {}: {e}", attempt.escrow)
                        });
                    }
                }
            }
            println!("  balance:   {}", wallet.balance().0);
            if let Some(e) = failed {
                return Err(e.context("run `name claim` again"));
            }
        }
    }
    Ok(())
}

/// The X account `handle` names at the names service, when this wallet
/// holds it ([`WalletService::own_account`]): the account whose name key a
/// `name` command signs with. The wallet keeps no list of its handles, so
/// the service's word on the handle is checked against the key this wallet
/// derives for the account it names.
async fn own_account(
    wallet: &WalletService<NetworkProver>,
    handle: &str,
) -> anyhow::Result<String> {
    wallet.own_account(handle).await?.ok_or_else(|| {
        anyhow::anyhow!(
            "@{} is not linked to this wallet: no wallet has registered it, or another \
             wallet's key holds it",
            glass_wallet::names::normalise_handle(handle).unwrap_or_default()
        )
    })
}

/// `name recover`: for each X account this wallet's keyfile records
/// ([`glass_wallet::Wallet::named_accounts`]) and each of `handles` this
/// wallet holds, take up its account's upload hint, pull from the couriers
/// its uploads named, and collect the payouts kept for its key. A saved
/// account needs no handle: the service answers those calls by the key
/// alone, whoever the account's handle names now. A handle this wallet
/// does not hold is said so and passed over. An account that fails (a
/// courier not read, a payout not credited) is said so and the rest are
/// still recovered; the first failure is then returned.
async fn recover(
    wallet: &mut WalletService<NetworkProver>,
    handles: &[String],
) -> anyhow::Result<()> {
    let done = recover_accounts(wallet, handles).await;
    println!("  balance:   {}", wallet.balance().0);
    done
}

/// [`recover`], without the balance.
async fn recover_accounts(
    wallet: &mut WalletService<NetworkProver>,
    handles: &[String],
) -> anyhow::Result<()> {
    // (account, how it is named here): a typed handle names its account
    // where one does; the rest are named by their X id.
    let mut accounts: Vec<(String, String)> = Vec::new();
    let mut failed = None;
    for handle in handles {
        let shown = glass_wallet::names::normalise_handle(handle).unwrap_or_else(|| handle.clone());
        match wallet.own_account(handle).await {
            Ok(Some(account)) => {
                if !accounts.iter().any(|(a, _)| *a == account) {
                    accounts.push((account, format!("@{shown}")));
                }
            }
            Ok(None) => {
                eprintln!("@{shown} is not linked to this wallet: nothing to recover for it")
            }
            Err(e) => {
                eprintln!("could not look @{shown} up ({e}); run `name recover {shown}` again");
                failed.get_or_insert(anyhow::Error::from(e));
            }
        }
    }
    for account in wallet.wallet().named_accounts() {
        if !accounts.iter().any(|(a, _)| *a == account) {
            let label = format!("X account {account}");
            accounts.push((account, label));
        }
    }
    if accounts.is_empty() && failed.is_none() {
        println!("no X account to recover: this wallet's keyfile names none");
    }
    for (account, label) in &accounts {
        if let Err(e) = recover_account(wallet, account, label).await {
            eprintln!("could not recover {label} ({e:#}); run `name recover` again");
            failed.get_or_insert(e);
        }
    }
    failed.map_or(Ok(()), Err)
}

/// Recover one X account, `label` naming it in what is printed.
async fn recover_account(
    wallet: &mut WalletService<NetworkProver>,
    account: &str,
    label: &str,
) -> anyhow::Result<()> {
    let recovered = wallet.recover_issued(account).await?;
    if recovered.moved {
        println!("took up the addresses this wallet's uploads for {label} named");
    } else {
        println!("no addresses to take up for {label}");
    }
    // A courier that cannot be read leaves the account's payouts to
    // collect all the same, and fails the account after, as does a payout
    // that could not be credited.
    let pulled = pull_recovered(wallet, &recovered.couriers).await;
    let collected = print_payouts(&wallet.collect_owed(account).await?);
    pulled.and(collected)
}

/// Pull from each courier this wallet's uploads named
/// ([`WalletService::recover_issued`], each once), the one it names now
/// included: tips paid to those uploads' addresses were delivered there,
/// and the addresses just taken up were not pulled from yet, wherever they
/// pointed. A courier that cannot be read is said so and the rest are
/// still pulled; the first such failure is then returned, since a tip
/// delivered there is not credited yet. The wallet's own courier is put
/// back after.
async fn pull_recovered(
    wallet: &mut WalletService<NetworkProver>,
    couriers: &[String],
) -> anyhow::Result<()> {
    let own = wallet.network().courier.clone();
    let mut pulled: Vec<&String> = Vec::new();
    let mut failed = None;
    for courier in couriers {
        if pulled.contains(&courier) {
            continue;
        }
        pulled.push(courier);
        // A name that is no courier URL is reported like one that cannot
        // be read.
        let pull = match wallet.set_courier(Some(courier.clone())) {
            Ok(()) => wallet.receive(Origin::Courier).await.map(|_| ()),
            Err(e) => Err(e),
        };
        match pull {
            Ok(_) => println!(
                "pulled from {courier}, a courier this wallet's uploads named: `name recover` \
                 pulls from it again"
            ),
            Err(e) => {
                eprintln!(
                    "could not pull from {courier}, a courier this wallet's uploads named ({e}); \
                     run `name recover` again"
                );
                failed.get_or_insert(anyhow::Error::from(e).context(format!(
                    "could not pull from {courier}, a courier this wallet's uploads named"
                )));
            }
        }
    }
    wallet.set_courier(own)?;
    failed.map_or(Ok(()), Err)
}

/// What collecting payouts did, one line each; then the first payout that
/// could not be credited, as an error, since it is credited only by
/// collecting again.
fn print_payouts(payouts: &[glass_wallet::service::Payout]) -> anyhow::Result<()> {
    let mut failed = None;
    for payout in payouts {
        match &payout.state {
            PayoutState::Credited {
                acknowledged: true, ..
            } => println!(
                "received {} from {} (@{})",
                payout.amount.0, payout.escrow, payout.handle
            ),
            PayoutState::Credited {
                awaiting_backup: true,
                ..
            } => println!(
                "received {} from {} (@{}); the names service is not told until the wallet's \
                 backup holds it, and the backup could not be updated: the service keeps it \
                 listed, and `name recover` tells it once the backup is",
                payout.amount.0, payout.escrow, payout.handle
            ),
            PayoutState::Credited { .. } => println!(
                "received {} from {} (@{}); the names service has not confirmed it was told: \
                 `name recover` tells it again",
                payout.amount.0, payout.escrow, payout.handle
            ),
            PayoutState::Arriving => println!(
                "{} from {} (@{}) is arriving: `name recover` collects it",
                payout.amount.0, payout.escrow, payout.handle
            ),
            PayoutState::Failed(e) => {
                eprintln!("could not collect {}: {e}", payout.escrow);
                failed.get_or_insert_with(|| {
                    anyhow::anyhow!("could not collect the payout from {}: {e}", payout.escrow)
                });
            }
        }
    }
    failed.map_or(Ok(()), Err)
}

fn print_account(account: &glass_wallet::names::Account) {
    println!("@{} (X id {})", account.handle, account.user_id);
    println!(
        "  requests:    {} unused of {}",
        account.unused, account.max_bundles
    );
}

async fn init(
    network: Network,
    storage: Box<FileStorage>,
    keyfile: &std::path::Path,
    prover: NetworkProver,
) -> anyhow::Result<WalletService<NetworkProver>> {
    let genesis = glass_core::ledger::StateRoot::of(&network.genesis());
    let (wallet, created) =
        WalletService::create_with_prover(network, ReqwestTransport::shared(), storage, prover)
            .await
            .map_err(|e| match e {
                Error::WalletExists(_) => {
                    anyhow::anyhow!("keyfile already exists at {}", keyfile.display())
                }
                e => e.into(),
            })?;
    println!("wallet created at {}", keyfile.display());
    println!("  address:  {}", hex::encode(created.address.to_bytes()));
    println!("  identity: {}", hex::encode(created.identity));
    if let Some(mnemonic) = created.mnemonic {
        println!("  mnemonic: {mnemonic}");
    }
    match created.binding {
        // A real root, but the ledger's first: bound with no history behind it.
        Binding::Root { root } if root == genesis => println!(
            "  ledger:   bound at the genesis root — a first spend proves uniqueness over all \
             history"
        ),
        Binding::Root { root } => {
            println!("  ledger:   bound at root {}", hex::encode(root.digest()))
        }
        Binding::Offline { reason } => {
            if let Some(reason) = reason {
                eprintln!("note: {reason}");
            }
            println!(
                "  ledger:   genesis root (created offline) — a first spend proves uniqueness \
                 over all history"
            )
        }
    }
    Ok(wallet)
}

/// Restore the account whose 12 words are on stdin from its backup.
async fn restore(
    network: Network,
    storage: Box<FileStorage>,
    keyfile: &std::path::Path,
    prover: NetworkProver,
) -> anyhow::Result<WalletService<NetworkProver>> {
    let mut words = String::new();
    std::io::stdin().read_line(&mut words)?;
    let transport = ReqwestTransport::shared();
    let mut wallet =
        WalletService::restore_with_prover(network, transport, storage, &words, prover)
            .await
            .map_err(|e| match e {
                Error::WalletExists(_) => {
                    anyhow::anyhow!("keyfile already exists at {}", keyfile.display())
                }
                e => e.into(),
            })?;
    println!("wallet restored at {}", keyfile.display());
    println!("  identity: {}", hex::encode(wallet.wallet().identity()));
    // The backup may predate an upload of bundles, or a claim, and the
    // account's handle may name another wallet by now. The name keys are
    // one per X account, derived from the account's id: the backup records
    // the accounts it handed addresses for, and those are recovered here,
    // whoever holds their handles now. An account linked after the backup
    // was saved is found from its handle alone.
    if wallet.network().names.is_some() {
        if !wallet.wallet().named_accounts().is_empty()
            && recover_accounts(&mut wallet, &[]).await.is_err()
        {
            eprintln!(
                "the wallet is restored, but not every X account it linked was recovered: run \
                 `name recover`"
            );
        }
        println!(
            "  names:    if this wallet linked X handles since its backup, run `name recover \
             <handle>...` to find tips sent to them"
        );
    }
    println!("  balance:  {}", wallet.balance().0);
    Ok(wallet)
}

/// Print a payment request for the receiving address chosen by
/// `new`/`index`, naming this wallet's courier.
async fn address(
    wallet: &mut WalletService<NetworkProver>,
    new: bool,
    index: Option<u32>,
    amount: Option<u64>,
    memo: Option<String>,
) -> anyhow::Result<()> {
    let amount = amount.map(Value);
    let request = match (new, index) {
        (true, _) => wallet.new_request(amount, memo).await?,
        (false, index) => wallet.request_at(index.unwrap_or(0), amount, memo)?,
    };
    println!("{}", request.encode()?);
    Ok(())
}

fn parse_hash(hash: &str) -> anyhow::Result<[u8; 32]> {
    hex::decode(hash)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .context("a hash is 64 hex digits")
}

fn parse_mailbox(mailbox: &str) -> anyhow::Result<MailboxId> {
    Ok(MailboxId(parse_hash(mailbox)?))
}

async fn contact(
    wallet: &mut WalletService<NetworkProver>,
    command: ContactCommand,
) -> anyhow::Result<()> {
    match command {
        ContactCommand::Card { rotate } => {
            let card = if rotate {
                wallet.rotate_public_card().await?
            } else {
                wallet.public_card().await?
            };
            println!("{}", card.encode()?);
        }
        ContactCommand::Add { name, card } => {
            let card = wallet.parse_request(&card)?;
            let id = wallet.add_contact(name, &card).await?;
            println!("contact {id} added; it is pending until they accept");
        }
        ContactCommand::List => {
            if wallet.contacts().is_empty() {
                println!("no contacts yet");
            }
            for c in wallet.contacts() {
                let state = if c.pending { "pending" } else { "" };
                println!(
                    "{:>3}  {:<8} {}  {}",
                    c.id,
                    state,
                    c.name,
                    c.card.0.encode()?
                );
            }
        }
        ContactCommand::Introductions => {
            let complete = report_couriers(&pull_courier(wallet, |_, _| {}).await?);
            if wallet.introductions().is_empty() {
                // None waiting only if every mailbox was checked.
                if complete {
                    println!("no introductions waiting");
                } else {
                    println!("pull incomplete: no introductions in the mailboxes checked");
                }
            }
            for i in wallet.introductions() {
                let hashes: Vec<String> = i
                    .requests
                    .iter()
                    .map(|r| Ok(hex::encode(r.request.request_hash()?)))
                    .collect::<anyhow::Result<_>>()?;
                println!(
                    "{}  {}  {} request(s){}",
                    hex::encode(i.card.mailbox().0),
                    i.posted_at,
                    i.requests.len(),
                    hashes.iter().map(|h| format!("  {h}")).collect::<String>()
                );
            }
        }
        ContactCommand::Accept { mailbox, name } => {
            let mailbox = parse_mailbox(&mailbox)?;
            report_couriers(&pull_courier(wallet, |_, _| {}).await?);
            let id = wallet.accept_introduction(mailbox, name).await?;
            println!("contact {id} added");
            if wallet.contact(id)?.reply_pending() {
                eprintln!(
                    "the acceptance could not be sent now; it is saved and sent by a later pull"
                );
            }
        }
        ContactCommand::Dismiss { mailbox, requests } => {
            let mailbox = parse_mailbox(&mailbox)?;
            let hashes = requests
                .iter()
                .map(|hash| parse_hash(hash))
                .collect::<anyhow::Result<Vec<_>>>()?;
            report_couriers(&pull_courier(wallet, |_, _| {}).await?);
            if !wallet.dismiss_introduction(mailbox, &hashes).await? {
                anyhow::bail!(
                    "the introduction carries requests other than those named; list introductions and decide again"
                );
            }
        }
        ContactCommand::Update {
            contact,
            courier,
            no_courier,
            new_card,
        } => match (contact, new_card) {
            (Some(id), true) => wallet.new_contact_card(id).await?,
            _ => {
                let courier = match (courier, no_courier) {
                    (Some(courier), _) => Some(courier),
                    (None, true) => None,
                    (None, false) => wallet.network().courier.clone(),
                };
                wallet.set_contacts_courier(contact, courier).await?
            }
        },
        ContactCommand::Rename { contact, name } => wallet.rename_contact(contact, name).await?,
        ContactCommand::Remove { contact } => {
            let removed = wallet.remove_contact(contact).await?;
            for hash in removed.cancelled {
                println!("cancelled request {}", hex::encode(hash));
            }
            for hash in removed.forgotten {
                println!(
                    "forgot request {} (not cancelled: it may still be paid)",
                    hex::encode(hash)
                );
            }
        }
        ContactCommand::ShareCard { on } => {
            if let Some(on) = on {
                wallet.set_share_card(on).await?;
            }
            println!("{}", if wallet.share_card() { "on" } else { "off" });
        }
    }
    Ok(())
}

async fn request(
    wallet: &mut WalletService<NetworkProver>,
    command: RequestCommand,
) -> anyhow::Result<()> {
    match command {
        RequestCommand::Send {
            contact,
            amount,
            memo,
        } => {
            let request = wallet
                .send_contact_request(contact, amount.map(Value), memo)
                .await?;
            println!("{}", hex::encode(request.request_hash()?));
        }
        RequestCommand::Cancel { contact, hash } => {
            wallet
                .cancel_contact_request(contact, parse_hash(&hash)?)
                .await?
        }
        RequestCommand::List { all } => {
            // What the keyfile holds is listed whether or not the courier
            // answers: every request a contact sent that is still open.
            refresh_requests(wallet).await;
            let name = |id| {
                wallet
                    .contact(id)
                    .map_or("a removed contact", |c| c.name.as_str())
            };
            let amount = |a: Option<Value>| a.map_or("any amount".to_string(), |a| a.0.to_string());
            let mut listed = false;
            for r in wallet.requests() {
                listed = true;
                println!(
                    "{}  from {}  {}  {}  open  {}",
                    hex::encode(r.hash()),
                    name(r.from),
                    amount(r.request.amount),
                    r.request.memo.as_deref().unwrap_or(""),
                    r.request.encode()?
                );
            }
            if all {
                for r in wallet
                    .received_requests()
                    .iter()
                    .filter(|r| r.state != RequestState::Open)
                {
                    listed = true;
                    println!(
                        "{}  from {}  {}  {}  {}",
                        hex::encode(r.hash),
                        name(r.from),
                        amount(r.amount()),
                        r.memo().unwrap_or(""),
                        r.state.as_str()
                    );
                }
                for r in wallet.wallet().contacts().paid_introduced() {
                    let request = &r.request.0;
                    listed = true;
                    println!(
                        "{}  from introduction {}  {}  {}  paid",
                        hex::encode(request.request_hash()?),
                        hex::encode(r.card.0),
                        amount(request.amount),
                        request.memo.as_deref().unwrap_or("")
                    );
                }
            }
            for (id, sent) in wallet.sent_requests() {
                if !all && sent.state != RequestState::Open {
                    continue;
                }
                listed = true;
                println!(
                    "{}  to {}  {}  {}  {}",
                    hex::encode(sent.request.0.request_hash()?),
                    name(id),
                    amount(sent.request.0.amount),
                    sent.request.0.memo.as_deref().unwrap_or(""),
                    sent.state.as_str()
                );
            }
            if !listed {
                println!("no requests waiting");
            }
        }
        RequestCommand::Dismiss { hash } => {
            let hash = parse_hash(&hash)?;
            refresh_requests(wallet).await;
            wallet.dismiss_request(hash).await?;
            let contacts = wallet.wallet().contacts();
            if contacts
                .list()
                .iter()
                .any(|c| contacts.declines(c.id).contains(&hash))
            {
                eprintln!(
                    "dismissed; the decline could not be sent now and is sent by a later pull"
                );
            }
        }
    }
    Ok(())
}

/// Pull the courier before listing or dismissing requests. A failure, or a
/// pull that did not check every mailbox, is reported, not returned: the
/// requests the keyfile holds are still listed and can be dismissed.
async fn refresh_requests(wallet: &mut WalletService<NetworkProver>) {
    match pull_courier(wallet, |_, _| {}).await {
        Ok(receipts) => {
            if !report_couriers(&receipts) {
                eprintln!(
                    "warning: requests were refreshed from the mailboxes checked only; \
                     the others' are as saved in the keyfile"
                );
            }
        }
        Err(e) => eprintln!(
            "warning: could not refresh requests from the courier ({e}); using the requests saved in the keyfile"
        ),
    }
}

fn history(wallet: &WalletService<NetworkProver>) {
    if wallet.history().is_empty() {
        println!("no transfers yet");
    }
    for t in wallet.history() {
        let when = t.timestamp.map_or("-".to_string(), |ts| ts.to_string());
        let (dir, sign) = match t.direction {
            Direction::Sent => ("sent", "-"),
            Direction::Received => ("received", "+"),
        };
        println!(
            "{:>3}  {when:>10}  {dir:<8} {sign}{:<8} {:<9} {}",
            t.id,
            t.amount.0,
            match t.status {
                // Accepted by the publisher, whose receipt promises it lands.
                Status::Published if wallet.holds_receipt() => "preconfirmed".to_string(),
                // In a validator-signed root, not ratcheted on yet.
                Status::L2Confirmed => "l2-confirmed".to_string(),
                status => format!("{status:?}").to_lowercase(),
            },
            hex::encode(t.counterparty.to_bytes()),
        );
        if let Some(link) = wallet.explorer_url(t).or_else(|| t.txid.clone()) {
            println!("{:>3}  {link}", "");
        }
        if let Some(courier) = t.courier.as_ref().or(t.request_courier.as_ref()) {
            println!("{:>3}  courier {courier}", "");
        }
        // Whom the wallet recorded the payment went to, not whom a later
        // request to its mailbox names.
        if let Some(contact) = wallet.payee(t) {
            println!("{:>3}  to contact {} ({})", "", contact.name, contact.id);
        }
        // The contact whose card key authenticated the coin's handoff.
        if let Some(contact) = wallet.payer(t) {
            println!("{:>3}  from contact {} ({})", "", contact.name, contact.id);
        }
        if let Some(Ok(card)) = t.payer_card.as_ref().map(|c| c.0.encode()) {
            println!("{:>3}  payer's card {card}", "");
        }
    }
}

/// Parse each `--to` group into a [`Recipient`]: the request, then an amount
/// (digits) and a destination (a courier URL, `-` for stdout, else a file),
/// each at most once. A file, or stdout, may be named by one group only: a
/// second proof would overwrite it or run into it.
fn recipients(
    wallet: &WalletService<NetworkProver>,
    groups: Vec<Vec<String>>,
    tell_sender: bool,
) -> anyhow::Result<Vec<Recipient>> {
    let recipients = groups
        .into_iter()
        .map(|group| {
            let mut values = group.into_iter();
            let to = wallet.parse_request(&values.next().context("--to needs a payee")?)?;
            let (mut amount, mut destination) = (None, None);
            for value in values {
                if value.chars().all(|c| c.is_ascii_digit()) {
                    anyhow::ensure!(amount.is_none(), "two amounts for one --to: {value}");
                    amount = Some(Value(value.parse()?));
                    continue;
                }
                anyhow::ensure!(
                    destination.is_none(),
                    "two destinations for one --to: {value}"
                );
                destination = Some(if value.starts_with("http://") || value.starts_with("https://")
                {
                    Destination::Courier(value)
                } else if value == "-" {
                    Destination::FileDownload
                } else if wallet.parse_request(&value).is_ok() {
                    anyhow::bail!(
                        "{value} is a payee, not an amount, a courier URL or a file: did you mean \
                         another --to?"
                    );
                } else {
                    Destination::File(value.into())
                });
            }
            Ok(Recipient {
                to,
                amount,
                destination,
                tell_sender,
                intent: None,
                attach_card: None,
                expect: None,
                require_unpaid: false,
                listed: None,
                note: None,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut files = Vec::new();
    let mut stdout = false;
    for recipient in &recipients {
        match &recipient.destination {
            Some(Destination::File(path)) => {
                anyhow::ensure!(
                    !files.contains(&path),
                    "two --to groups write their proof to {}",
                    path.display()
                );
                files.push(path);
            }
            Some(Destination::FileDownload) => {
                anyhow::ensure!(!stdout, "two --to groups write their proof to stdout");
                stdout = true;
            }
            _ => {}
        }
    }
    Ok(recipients)
}

async fn pay(
    wallet: &mut WalletService<NetworkProver>,
    to: Vec<Vec<String>>,
    timeout: u64,
    tell: bool,
) -> anyhow::Result<()> {
    let recipients = recipients(wallet, to, tell)?;
    // A handoff on stdout stays alone there, as with `deliver <id> -`.
    let to_stdout = recipients
        .iter()
        .any(|r| matches!(r.destination, Some(Destination::FileDownload)));
    let mut out: Box<dyn Write> = if to_stdout {
        Box::new(std::io::stderr())
    } else {
        Box::new(std::io::stdout())
    };
    let paid = wallet
        .pay(recipients, Duration::from_secs(timeout), tokio::time::sleep)
        .await?;
    print_published(&mut out, &paid.published)?;
    for (id, delivered) in &paid.deliveries {
        match delivered {
            Ok(delivered) => print_delivered(*id, delivered),
            Err(e) => eprintln!("payment {id}: delivery failed ({e}); `deliver {id}` to retry"),
        }
    }
    match &paid.ratcheted {
        Some(ratcheted) => writeln!(
            out,
            "paid: ratcheted on {} at root {}",
            ratcheted.nullifier,
            hex::encode(ratcheted.anchored_at.digest())
        )?,
        None => writeln!(
            out,
            "published, not on the ledger after {timeout}s: payments {:?} are handed over \
             pending the sigil, and their payees complete them once it lands; run `ratchet` \
             once it lands to pay again (a later `pay` ratchets first)",
            paid.ids
        )?,
    }
    writeln!(out, "  balance:   {}", wallet.balance().0)?;
    // A script reading the handoff from stdout must not take an empty one
    // for success.
    anyhow::ensure!(
        !to_stdout
            || paid
                .deliveries
                .iter()
                .any(|(_, d)| matches!(d, Ok(Delivered::Download(_)))),
        "no handoff was written to stdout: no receipt was held; `deliver <id> -` once the \
         payment is ratcheted"
    );
    Ok(())
}

/// Make one coin. The coin code it prints is the sender's own handle on the
/// coin, for `deliver` once the payment is ratcheted on.
async fn create_coin(
    wallet: &mut WalletService<NetworkProver>,
    to: &str,
    amount: Option<u64>,
) -> anyhow::Result<()> {
    let request = wallet.parse_request(to)?;
    let amount = request.amount_to_pay(amount.map(Value))?;
    let sent = wallet.create_outgoing_coin(&request, amount).await?;
    println!("coin created");
    println!(
        "  to:        {}",
        hex::encode(request.opening.address().to_bytes())
    );
    println!("  amount:    {}", amount.0);
    match &request.courier {
        Some(courier) => println!("  courier:   {courier} (`deliver` sends the proof there)"),
        None => println!("  courier:   none — `deliver` it into a file and hand it over yourself"),
    }
    if let Some(memo) = &request.memo {
        println!("  memo:      {memo}");
    }
    println!("  balance:   {}", sent.balance.0);
    println!("  nullifier (on next publish): {}", sent.nullifier);
    println!();
    println!("coin code — once `publish` has run, `deliver <code>` hands the recipient");
    println!("its coin, pending the sigil; after `ratchet`, its proof:");
    println!("  {}", sent.code);
    Ok(())
}

async fn publish(wallet: &mut WalletService<NetworkProver>) -> anyhow::Result<()> {
    let published = wallet.publish().await?;
    wallet.deliver_pending().await;
    print_published(&mut std::io::stdout(), &published)?;
    println!(
        "its payees hold their coins pending and complete them once it lands; run `ratchet` \
         once it lands to pay again"
    );
    Ok(())
}

fn print_published(
    out: &mut dyn Write,
    published: &glass_wallet::service::Finalised,
) -> std::io::Result<()> {
    if let Some(checks) = &published.checks {
        writeln!(
            out,
            "  lifetime:  nullifier unspent from the account's anchor to the tip ({} tiles, via \
             {})",
            checks.tiles, checks.via
        )?;
    }
    if published.resigned {
        writeln!(
            out,
            "the pending sigil's anchor had gone stale: proven dead and signed again"
        )?;
    }
    if published.resubmitted {
        writeln!(out, "resubmitted the pending sigil")?;
    }
    if published.already_published {
        writeln!(out, "note: this sigil is already in the ledger")?;
        writeln!(out, "state published")?;
    } else {
        writeln!(
            out,
            "state published (preconfirmed: the receipt promises it lands)"
        )?;
    }
    writeln!(out, "  nullifier: {}", published.nullifier)
}

async fn ratchet(wallet: &mut WalletService<NetworkProver>) -> anyhow::Result<()> {
    match wallet.ratchet().await? {
        RatchetOutcome::Landed(ratcheted) => {
            println!("ratcheted on nullifier {}", ratcheted.nullifier);
            println!("  publication: {}", ratcheted.publication);
            println!(
                "  anchored at: {}",
                hex::encode(ratcheted.anchored_at.digest())
            );
            for t in &ratcheted.confirmed {
                println!(
                    "  confirmed:   payment {} ({} to {}){}",
                    t.id,
                    t.amount.0,
                    hex::encode(t.counterparty.to_bytes()),
                    match t.courier.as_ref().or(t.request_courier.as_ref()) {
                        Some(_) => format!(" — `deliver {}` sends its proof", t.id),
                        None => format!(" — `deliver {} <file>` for a manual handoff", t.id),
                    }
                );
            }
        }
        RatchetOutcome::NotLanded { blocks_until_stale } => println!(
            "not on the ledger yet; the sigil can still land in {blocks_until_stale} blocks"
        ),
        RatchetOutcome::Replaced { nullifier } => println!(
            "the sigil could no longer land: it was proven dead, and the same state signed \
             again and submitted under nullifier {nullifier}; `ratchet` again once it lands"
        ),
    }
    for (id, delivered) in wallet.deliver_completed().await {
        match delivered {
            Ok(delivered) => print_delivered(id, &delivered),
            Err(error) => {
                eprintln!("payment {id}: proof delivery failed: {error}; retry `deliver {id}`")
            }
        }
    }
    Ok(())
}

/// The sent payment `payment` names: a history id or a coin code.
fn sent_payment(wallet: &WalletService<NetworkProver>, payment: &str) -> anyhow::Result<Transfer> {
    let sent = |t: &&Transfer| t.direction == Direction::Sent;
    let found = match payment.parse::<u64>() {
        Ok(id) => wallet.history().iter().filter(sent).find(|t| t.id == id),
        Err(_) => {
            let code: CoinCode = payment.trim().parse()?;
            wallet
                .history()
                .iter()
                .filter(sent)
                .find(|t| t.coin == code.identifier)
        }
    };
    found
        .cloned()
        .with_context(|| format!("no sent payment {payment}"))
}

async fn deliver(
    wallet: &mut WalletService<NetworkProver>,
    payment: &str,
    destination: Option<&str>,
) -> anyhow::Result<()> {
    let transfer = sent_payment(wallet, payment)?;
    let destination = match destination {
        Some("-") => Destination::FileDownload,
        Some(url) if url.starts_with("http://") || url.starts_with("https://") => {
            Destination::Courier(url.to_string())
        }
        Some(path) => Destination::File(path.into()),
        None => Destination::Courier(
            transfer
                .request_courier
                .clone()
                .or(transfer.courier.clone())
                .context(
                    "the payee names no courier: give a courier URL, a file, or `-` for stdout",
                )?,
        ),
    };
    let delivered = wallet.deliver(transfer.id, destination).await?;
    print_delivered(transfer.id, &delivered);
    Ok(())
}

/// The L1 network addresses are checked against: Mutinynet is a signet;
/// a local ledger has none, so any network's address is taken.
fn l1_network(chain: Chain) -> Option<L1Network> {
    match chain {
        Chain::Main => Some(L1Network::Bitcoin),
        Chain::Test => Some(L1Network::Signet),
        Chain::Local => None,
    }
}

fn withdrawal_network(da: Option<&str>, chain: Chain) -> Option<L1Network> {
    if da == Some("regtest") {
        Some(L1Network::Regtest)
    } else {
        l1_network(chain)
    }
}

/// What a Lightning payment through the payout service is made with: the
/// sats the payee receives and the routing fee cap the coin funds besides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LightningCost {
    pub recipient: u64,
    pub fee_cap_sats: u64,
}

impl LightningCost {
    /// The most the payment debits: the recipient amount and the cap.
    pub fn debit(&self) -> u64 {
        self.recipient.saturating_add(self.fee_cap_sats)
    }
}

/// What paying `amount` to `to`, a Lightning address or BOLT11 invoice,
/// is made with. An invoice naming an amount must name `amount`, which the
/// payee receives, and the cap is added to the debit; for an address or an
/// amountless invoice `amount` is the whole budget, and the cap comes out
/// of it. The cap is the payout service's quote for that amount, or, when
/// `intent` already names a payment of this wallet's, the cap recorded for
/// it: a retry under an intent pays under the terms it was recorded with,
/// and one that asks other terms is refused as it would be with any cap.
/// Nothing is spent here; a quote that cannot be had fails.
pub async fn lightning_cost(
    wallet: &WalletService<NetworkProver>,
    to: &str,
    amount: u64,
    intent: Option<&str>,
) -> anyhow::Result<LightningCost> {
    let to = glass_wallet::lightning::destination(to);
    // An address's invoices are made for the amount asked: only a pasted
    // invoice can fix what the payee receives.
    let fixed = !to.contains('@') && {
        let info = glass_core::lightning::parse_lightning_invoice(to, None, 0)?;
        if info.amount_msat.is_some() {
            info.check_amount(Value(amount))?;
        }
        info.amount_msat.is_some()
    };
    let earlier = intent.and_then(|intent| {
        wallet
            .lightning_payments()
            .iter()
            .find(|p| p.intent.as_deref() == Some(intent))
    });
    let fee_cap_sats = match earlier {
        Some(payment) => payment.fee_cap_sats,
        None => wallet
            .lightning_fee_quote(to, amount)
            .await
            .context("no routing fee quote from the Lightning payout service; nothing was paid")?,
    };
    let recipient = if fixed {
        amount
    } else {
        amount
            .checked_sub(fee_cap_sats)
            .filter(|recipient| *recipient > 0)
            .with_context(|| {
                format!(
                    "a routing fee cap of {fee_cap_sats} sats leaves nothing of {amount} sats \
                     for the payee; nothing was paid"
                )
            })?
    };
    Ok(LightningCost {
        recipient,
        fee_cap_sats,
    })
}

/// Pay `to`, a Lightning address or invoice, through the Lightning payout
/// service, with the routing fee cap [`lightning_cost`] finds.
pub async fn pay_lightning(
    wallet: &mut WalletService<NetworkProver>,
    to: &str,
    amount: u64,
    timeout: u64,
    intent: Option<&str>,
) -> anyhow::Result<glass_wallet::LightningPayment> {
    pay_lightning_with_token(wallet, to, amount, timeout, None, intent).await
}

/// [`pay_lightning`], with the withdrawal token a gated service needs.
async fn pay_lightning_with_token(
    wallet: &mut WalletService<NetworkProver>,
    to: &str,
    amount: u64,
    timeout: u64,
    token: Option<Vec<u8>>,
    intent: Option<&str>,
) -> anyhow::Result<glass_wallet::LightningPayment> {
    let cost = lightning_cost(wallet, to, amount, intent).await?;
    // A retry answered with a payment already made shows that payment's
    // terms below, not what it is about to pay.
    let made = intent.is_some_and(|intent| {
        wallet.lightning_payments().iter().any(|p| {
            p.intent.as_deref() == Some(intent) && p.state != glass_wallet::LightningState::Recorded
        })
    });
    if !made {
        println!(
            "Paying Lightning to {}: {} sats to the payee, with a routing fee cap of {} sats",
            glass_wallet::lightning::destination(to),
            cost.recipient,
            cost.fee_cap_sats
        );
        println!(
            "  most debited: {} sats; whatever routing does not use of the cap comes back \
             once the payment settles",
            cost.debit()
        );
    }
    let payment = wallet
        .pay_lightning_with_token(
            to,
            Value(cost.recipient),
            cost.fee_cap_sats,
            token,
            None,
            intent,
            Duration::from_secs(timeout),
            tokio::time::sleep,
        )
        .await?;
    // The payment's own terms: a retry under an intent answers with the
    // payment made then.
    println!(
        "Lightning payment of {} sats to {}: paid to the Lightning payout service as payment {}",
        payment.amount.0,
        payment.to.text(),
        payment.payment.map_or("?".into(), |id| id.to_string())
    );
    println!(
        "  withdrawal:  {}",
        wallet.wallet().lightning_withdrawal(&payment.payout)
    );
    println!("  fee cap:     {} sats", payment.fee_cap_sats);
    let handed_over = payment.payment.is_some_and(|id| {
        wallet
            .history()
            .iter()
            .any(|t| t.id == id && t.handoff_delivered)
    });
    if handed_over {
        println!(
            "  it pays Lightning once it holds the coin, or pays the coins back if Lightning \
             fails; run `wallet withdrawals` to follow it"
        );
    } else {
        // Spent, but the service has not got the coin: it can neither pay
        // nor pay back until the handoff reaches its courier.
        eprintln!(
            "  the coin was not handed to the payout service's courier yet; run \
             `wallet withdrawals` to hand it over again and follow the payment"
        );
    }
    println!("  balance:   {}", wallet.balance().0);
    Ok(payment)
}

#[allow(clippy::too_many_arguments)]
async fn withdraw(
    wallet: &mut WalletService<NetworkProver>,
    to: &str,
    amount: u64,
    timeout: u64,
    token: Option<Vec<u8>>,
    reuse_script: bool,
    intent: Option<&str>,
    address_network: Option<L1Network>,
) -> anyhow::Result<()> {
    let destination = to.trim();
    let invoice = if destination
        .get(..10)
        .is_some_and(|s| s.eq_ignore_ascii_case("lightning:"))
    {
        destination[10..].trim()
    } else {
        destination
    };
    let lightning = invoice.to_ascii_lowercase().starts_with("ln")
        || (invoice.contains('@') && !invoice.contains(char::is_whitespace));
    if lightning {
        return pay_lightning_with_token(wallet, invoice, amount, timeout, token, intent)
            .await
            .map(|_| ());
    }
    let withdrawn = {
        let script = script_of_address(destination, address_network)
            .context("--to must be a Bitcoin address, output script or Lightning invoice")?;
        let timeout = Duration::from_secs(timeout);
        let withdrawn = if reuse_script {
            wallet
                .withdraw_reusing_script(script, Value(amount), token, timeout, tokio::time::sleep)
                .await
        } else {
            wallet
                .withdraw_with(script, Value(amount), token, timeout, tokio::time::sleep)
                .await
        };
        match withdrawn {
            Err(e @ glass_wallet::service::Error::WithdrawalScriptReused { .. }) => {
                return Err(anyhow::Error::from(e)
                    .context("nothing was spent; pass --reuse-script to withdraw to it anyway"));
            }
            withdrawn => withdrawn?,
        }
    };
    let mut out = std::io::stdout();
    print_published(&mut out, &withdrawn.published)?;
    println!(
        "withdrawal {} of {amount} to {}",
        withdrawn.id,
        hex::encode(&withdrawn.script)
    );
    println!("  key:       {}", hex::encode(withdrawn.key));
    match &withdrawn.acknowledged {
        Some(acknowledged) => println!(
            "  claim:     acknowledged by the bridge ({}). Run `wallet withdrawals` to check.",
            state_name(&acknowledged.state)
        ),
        None => println!(
            "  claim:     not with the bridge yet — `withdrawals` claims it once the payment is \
             published or ratcheted"
        ),
    }
    if let Some(error) = &withdrawn.claim_error {
        eprintln!(
            "withdrawal {} is already created and published: {error}; do not repeat withdraw; run `wallet withdrawals` to retry this claim{}",
            withdrawn.id,
            if withdrawn.claim_token_refused {
                format!(
                    ", with `--token <hex> --payment {id}` for another token, of this \
                     withdrawal's bridge: `wallet withdrawal-tokens <post address> --payment {id}`",
                    id = withdrawn.id
                )
            } else {
                String::new()
            }
        );
    }
    match &withdrawn.ratcheted {
        Some(ratcheted) => println!(
            "ratcheted on {} at root {}",
            ratcheted.nullifier,
            hex::encode(ratcheted.anchored_at.digest())
        ),
        None => println!(
            "published, not on the ledger after {timeout}s; run `ratchet` once it lands, \
             and `withdrawals` to retry or check the claim"
        ),
    }
    println!("  balance:   {}", wallet.balance().0);
    Ok(())
}

fn state_name(state: &glass_wallet::bridge::ClaimState) -> &'static str {
    match state {
        glass_wallet::bridge::ClaimState::Acknowledged => "acknowledged",
        glass_wallet::bridge::ClaimState::PayoutRecorded { .. } => "payout_recorded",
        glass_wallet::bridge::ClaimState::Expired => "expired",
        glass_wallet::bridge::ClaimState::Rejected { .. } => "rejected",
    }
}

/// The post gate tokens come from: that of the bridge withdrawal `payment`
/// was made at, or, with none named, of the bridge `withdraw` names.
async fn withdrawal_gate<P: AccountProver>(
    wallet: &WalletService<P>,
    payment: Option<u64>,
) -> anyhow::Result<Option<glass_wallet::withdrawal_tokens::Gate>> {
    Ok(match payment {
        Some(payment) => wallet.withdrawal_bridge_gate(payment).await?,
        None => wallet.withdrawal_gate().await?,
    })
}

fn no_gate(payment: Option<u64>) -> String {
    match payment {
        Some(payment) => format!(
            "the bridge withdrawal {payment} was made at has no post gate: its claim needs no token"
        ),
        None => "this bridge has no post gate: withdraw needs no token".into(),
    }
}

/// What `withdrawal-code` says of `gate`: what to post, where to sign in,
/// and the command that then gets the tokens.
fn withdrawal_steps<P: AccountProver>(
    wallet: &WalletService<P>,
    gate: &glass_wallet::withdrawal_tokens::Gate,
    payment: Option<u64>,
) -> Vec<String> {
    let payment = payment.map_or(String::new(), |id| format!(" --payment {id}"));
    let post = |lines: &mut Vec<String>| {
        lines.push(format!(
            "post on X with this code: {}",
            wallet.withdrawal_post_code(gate)
        ));
        for text in &gate.require {
            lines.push(format!("the post must also contain: {text}"));
        }
    };
    let mut lines = Vec::new();
    if gate.signin.is_none() {
        post(&mut lines);
        lines.push(format!(
            "then `wallet withdrawal-tokens <post address>{payment}` for {} tokens",
            gate.tokens
        ));
        return lines;
    }
    for (provider, name) in [(SignInProvider::X, "X"), (SignInProvider::GitHub, "GitHub")] {
        let Some(url) = wallet.withdrawal_sign_in_url(gate, provider) else {
            return vec!["the bridge names no usable sign-in address".into()];
        };
        lines.push(format!("with an account of {name}:"));
        let address = if gate.needs_post(provider) {
            post(&mut lines);
            " <post address>"
        } else {
            ""
        };
        lines.push(format!("sign in at {url}"));
        lines.push(format!(
            "then `wallet withdrawal-tokens{address} --pass <pass>{payment}` within ten minutes for {} token{}, the pass being what follows `pass=` in the address the sign-in returns to",
            gate.tokens,
            if gate.tokens == 1 { "" } else { "s" }
        ));
    }
    lines
}

/// Claim a post, a sign-in pass or both for withdrawal tokens. With `payment` named, at the bridge
/// that withdrawal was made at, under its gate: a replacement token for its
/// claim (`withdrawals --token <hex> --payment <id>`) is taken only there,
/// whatever bridge `withdraw` names now. Without, at the bridge `withdraw`
/// names, for new withdrawals.
pub async fn withdrawal_tokens<'a, P: AccountProver>(
    wallet: &WalletService<P>,
    claim: impl Into<TokenClaim<'a>>,
    payment: Option<u64>,
) -> anyhow::Result<Vec<Vec<u8>>> {
    let gate = withdrawal_gate(wallet, payment)
        .await?
        .with_context(|| no_gate(payment))?;
    Ok(match payment {
        Some(payment) => wallet.withdrawal_tokens_for(payment, &gate, claim).await?,
        None => wallet.withdrawal_tokens(&gate, claim).await?,
    })
}

/// Refresh the bridge's word on each withdrawal and hand any claim not yet
/// with it over, `token` replacing the token of `payment` (or the oldest
/// unacknowledged one). A claim is handed over when the bridge has not
/// acknowledged it, its attempt is to be replaced (expired or rejected), or
/// the polling found the bridge no longer holds it; one the polling found
/// held, payout pending, is not sent again.
///
/// A token is of one bridge's gate, and the wallet cannot tell which from
/// the token, so with `payment` not named a token is refused, before any
/// claim, while the unacknowledged withdrawals are at more than one bridge,
/// or the oldest is at another than the one `withdraw` names (or none is
/// named): the token, got without a withdrawal named, is of that bridge,
/// and the oldest's would only refuse it, and keep it with the withdrawal
/// all the same. Named, the token goes to that withdrawal's bridge. Either
/// way, the token is refused, before any claim, unless that bridge's status
/// names the key kept with the withdrawal: one there under another key
/// would spend it on a claim whose acknowledgement the wallet then refuses.
/// That is read just before the claim, so a bridge changing its key in
/// between is not caught before the token is sent.
///
/// Every withdrawal carries the bridge it was made at and its key, so this
/// needs no bridge configured: a wallet whose `withdraw` was removed still
/// follows and claims the withdrawals it made.
///
/// Each withdrawal is asked after at the bridge it was made at, so one
/// bridge out of reach, or answering wrongly, stops neither the polling nor
/// the claims of withdrawals at another: they are all tried, each claim's
/// result said as it goes, and an error returned after them. That is the
/// first to occur: the polling's, else the first claim not handed over.
/// Every claim's failure is said on its own line as it goes, so one not
/// returned is still reported. A claim not made because its payment has no
/// handoff yet (not published with a receipt held, nor ratcheted on) is
/// waiting, not failed: `withdraw` leaves it so, to be claimed by a later
/// run once the payment is out.
pub async fn claim_withdrawals<P: AccountProver>(
    wallet: &mut WalletService<P>,
    mut token: Option<Vec<u8>>,
    payment: Option<u64>,
) -> anyhow::Result<()> {
    // Learn expiry before choosing retries. The service proves a pending
    // candidate dead and re-signs before claiming its replacement.
    //
    // Expiry is learnt only from a verified answer of the withdrawal's own
    // bridge, and a withdrawal whose bridge failed to answer keeps the
    // outcome it had: none, for every withdrawal polled. Such a withdrawal
    // is acknowledged already, and is not claimed again below: its bridge
    // just failed to answer, and a claim sent there would only add a
    // second failure to the polling's. So going on after a poll failed
    // acts on nothing stale. Only a failure of the poll itself goes on;
    // one of the wallet or its storage (settling, saving the outcomes
    // learnt) stops here, as every claim would meet it.
    let (unheld, polled) = match wallet.poll_withdrawals().await? {
        (unheld, Ok(())) => (unheld, None),
        (
            unheld,
            Err(
                e @ (glass_wallet::service::Error::Bridge(_)
                | glass_wallet::service::Error::WrongClaim
                | glass_wallet::service::Error::BadAcknowledgement
                | glass_wallet::service::Error::WrongPayout),
            ),
        ) => (unheld, Some(e)),
        (_, Err(e)) => return Err(e.into()),
    };
    // The replacement token goes to one unacknowledged withdrawal: the one
    // named, or the oldest when they are all at one bridge. Say so before
    // any claim if there is none, or the oldest is not plainly the one.
    let replace = match &token {
        Some(_) => {
            let waiting: Vec<&glass_wallet::Withdrawal> = wallet
                .withdrawals()
                .iter()
                .filter(|w| !w.claimed())
                .collect();
            let chosen = waiting
                .iter()
                .find(|w| payment.is_none_or(|named| named == w.payment))
                .with_context(|| match payment {
                    Some(id) => format!(
                        "withdrawal {id} is not waiting for the bridge's acknowledgement: --token replaces the token of one that is"
                    ),
                    None => "no withdrawal is waiting for the bridge's acknowledgement: --token has nothing to replace".into(),
                })?;
            if payment.is_none()
                && waiting
                    .iter()
                    .any(|w| (&w.bridge, &w.bridge_key) != (&chosen.bridge, &chosen.bridge_key))
            {
                let candidates: Vec<String> = waiting
                    .iter()
                    .map(|w| format!("withdrawal {} at {}", w.payment, w.bridge))
                    .collect();
                anyhow::bail!(
                    "withdrawals at more than one bridge are waiting for its acknowledgement ({}): \
                     name the one --token is for with --payment <id>, the token got with \
                     `wallet withdrawal-tokens <post address> --payment <id>`",
                    candidates.join(", ")
                );
            }
            // A token got without a withdrawal named is of the bridge
            // `withdraw` names (`withdrawal-tokens <post>`). Unless that is
            // the chosen withdrawal's own bridge, the token is not plainly
            // for it, and is refused as above. URLs are compared as the
            // bridge's client reaches them, trailing slashes aside.
            let configured = wallet.network().withdraw.as_deref();
            if payment.is_none() && configured.is_none_or(|url| !same_bridge(url, &chosen.bridge)) {
                let id = chosen.payment;
                anyhow::bail!(
                    "withdrawal {id} is waiting for the acknowledgement of the bridge at {}, \
                     which is not the bridge `withdraw` names ({}): name it with --payment {id}, \
                     the token got from its bridge with \
                     `wallet withdrawal-tokens <post address> --payment {id}` and given with \
                     `wallet withdrawals --token <hex> --payment {id}`",
                    chosen.bridge,
                    configured.map_or("none is set".to_string(), |url| format!("at {url}")),
                );
            }
            // The token is spent by the bridge that takes it, before the
            // wallet checks the acknowledgement under the key kept with the
            // withdrawal. A bridge at that address under another key would
            // spend it on a claim whose acknowledgement is then refused, so
            // its key is read first, and the token is not used unless it is
            // the kept one. This is a check before sending, not a guarantee:
            // the bridge could change its key between it and the claim.
            let (id, url) = (chosen.payment, chosen.bridge.clone());
            if let Err(e) = wallet.withdrawal_bridge_gate(id).await {
                let reason = if matches!(
                    e,
                    Error::Bridge(glass_wallet::bridge::ClientError::KeyChanged)
                ) {
                    format!(
                        "the bridge at {url} no longer reports the key withdrawal {id} was made under"
                    )
                } else {
                    format!(
                        "the key of the bridge at {url}, which withdrawal {id} was made at, could not be read"
                    )
                };
                return Err(anyhow::Error::from(e).context(format!(
                    "{reason}: --token was not used, and the token is kept unspent"
                )));
            }
            Some(id)
        }
        None => None,
    };
    // Sent: each claim the bridge has not acknowledged, each to be replaced
    // (expired or rejected), and each the polling found its bridge no
    // longer holds. A claim the polling found held, under its saved key, is
    // left to stand while its payout is pending; one it could not ask after
    // is left to the polling's error.
    let unclaimed = wallet.withdrawals_to_claim(&unheld);
    let mut failed = polled
        .map(|e| anyhow::Error::from(e).context("withdrawals: not refreshed at every bridge"));
    for payment in unclaimed {
        let claimed = match token.take_if(|_| replace == Some(payment)) {
            Some(token) => wallet.claim_withdrawal_with(payment, token).await,
            None => wallet.claim_withdrawal(payment).await,
        };
        match claimed {
            Ok(_) => eprintln!("withdrawal {payment}: claim handed to the bridge"),
            Err(Error::Wallet(
                glass_wallet::WalletError::NotFinalised | glass_wallet::WalletError::NoReceipt,
            )) => eprintln!(
                "withdrawal {payment}: not claimed yet: its payment has no handoff until it is \
                 published with a receipt or ratcheted on"
            ),
            Err(e) => {
                eprintln!(
                    "withdrawal {payment}: not claimed ({e}){}",
                    // A gated bridge that will not take this withdrawal's
                    // token names the token in its refusal. The replacement
                    // must be of that withdrawal's bridge.
                    if matches!(
                        e,
                        Error::Bridge(glass_wallet::bridge::ClientError::Token(_))
                    ) {
                        format!(
                            "; get a token from its bridge with `wallet withdrawal-tokens <post address> --payment {payment}` and retry with `wallet withdrawals --token <hex> --payment {payment}`"
                        )
                    } else {
                        String::new()
                    }
                );
                if failed.is_none() {
                    failed = Some(
                        anyhow::Error::from(e)
                            .context(format!("withdrawal {payment}: claim not handed over")),
                    );
                }
            }
        }
    }
    failed.map_or(Ok(()), Err)
}

/// Whether bridge URLs `a` and `b` reach the same bridge: equal but for
/// trailing slashes, which its client drops.
fn same_bridge(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

async fn withdrawals(
    wallet: &mut WalletService<NetworkProver>,
    token: Option<Vec<u8>>,
    payment: Option<u64>,
) -> anyhow::Result<()> {
    // The bridge and the Lightning payout service are asked apart: one that
    // cannot be reached does not hide the other's payments. What the
    // keyfile holds is listed either way. Each withdrawal is refreshed and
    // claimed at the bridge it was made at, which it names itself, so with
    // or without `withdraw` set: a wallet that no longer names a bridge
    // still recovers the withdrawals it made. A Lightning payment likewise
    // is refreshed at the payout service it was made through, and never at
    // another. `claim_withdrawals` says itself what failed: the polling, a
    // claim, or the `--token` asked for.
    let onchain = match claim_withdrawals(wallet, token, payment).await {
        Ok(()) => wallet.refresh_withdrawals().await.map_err(|e| {
            anyhow::Error::from(e).context("withdrawals: not refreshed at every bridge")
        }),
        Err(e) => Err(e),
    };
    let open_lightning = wallet
        .lightning_payments()
        .iter()
        .any(|p| !p.state.is_final());
    let lightning = if wallet.network().withdraw.is_some() || open_lightning {
        // A sigil signed whose publisher answer never came (the process
        // stopped, the answer was lost) is sent again first, as `publish`
        // sends it: without the receipt its coins cannot be handed over
        // pending, and the service pays a coin only once it holds it.
        if wallet.ratchet_pending() && !wallet.holds_receipt() {
            match wallet.publish().await {
                Ok(published) => print_published(&mut std::io::stderr(), &published)?,
                Err(e) => {
                    eprintln!("the pending sigil was not sent again ({e}); retry with `publish`")
                }
            }
        }
        // A payment to the service whose coin never reached its courier is
        // handed over again first: the service cannot pay or pay back a
        // coin it has not got.
        wallet.deliver_pending().await;
        for (id, result) in wallet.deliver_completed().await {
            if let Err(e) = result {
                eprintln!("payment {id}: not handed over ({e})");
            }
        }
        // Not refreshed (the service out of reach, or the wallet not saved
        // with what it said): the payments are listed as last known, and
        // the error returned after them, as the bridge's is, so the command
        // does not succeed on a listing that is not current.
        match wallet.refresh_lightning().await {
            Ok(payments) => (payments, None),
            Err(e) => (wallet.lightning_payments().to_vec(), Some(e)),
        }
    } else {
        (wallet.lightning_payments().to_vec(), None)
    };
    let (lightning, lightning_error) = lightning;
    for p in &lightning {
        let standing = match &p.state {
            glass_wallet::LightningState::Paid {
                preimage, fee_msat, ..
            } => format!(
                "paid over Lightning (preimage {}, routing fee {fee_msat} msat of a {}-sat cap)",
                hex::encode(preimage),
                p.fee_cap_sats
            ),
            glass_wallet::LightningState::Refunded => "paid back".to_string(),
            glass_wallet::LightningState::Refunding => format!(
                "Lightning failed ({}); being paid back",
                p.reason.as_deref().unwrap_or("no route")
            ),
            glass_wallet::LightningState::Sending => match &p.reason {
                Some(reason) => format!("sending; last attempt failed: {reason}"),
                None => "sending".to_string(),
            },
            glass_wallet::LightningState::Lost => format!(
                "not paid: the coin did not reach the service{}",
                p.reason
                    .as_deref()
                    .map_or(String::new(), |reason| format!(" ({reason})"))
            ),
            glass_wallet::LightningState::Kept => format!(
                "kept by the service, which cannot pay it back ({})",
                p.reason.as_deref().unwrap_or("no usable refund request")
            ),
            glass_wallet::LightningState::Recorded => "recorded, not paid".to_string(),
        };
        println!(
            "{:>3}  {:<8} to {}  {standing}",
            p.payment.map_or("-".into(), |id| id.to_string()),
            p.amount.0,
            p.to.text()
        );
    }
    let (withdrawals, bridge_error) = match onchain {
        Ok(withdrawals) => (withdrawals, None),
        Err(e) => (wallet.withdrawals().to_vec(), Some(e)),
    };
    if withdrawals.is_empty() && lightning.is_empty() {
        println!("no withdrawals yet");
    }
    for w in withdrawals {
        let transfer = wallet
            .history()
            .iter()
            .find(|t| t.id == w.payment)
            .cloned()
            .context("a withdrawal's payment is in the history")?;
        let standing = match (&w.outcome, w.claimed()) {
            (Some(WithdrawalOutcome::Recorded { recorded_at }), _) => {
                format!("payout recorded (Unix time {recorded_at})")
            }
            (Some(WithdrawalOutcome::Expired), _) => {
                "expired: no retained inclusion; retry with a later handoff or completed proof"
                    .to_string()
            }
            (Some(WithdrawalOutcome::Rejected(reason)), _) => format!("rejected: {reason}"),
            (None, true) => "claimed, awaiting the sigil's depth".to_string(),
            (None, false) => "unclaimed".to_string(),
        };
        println!(
            "{:>3}  {:<8} to {}  {standing}",
            w.payment,
            transfer.amount.0,
            hex::encode(w.opening.onchain_script())
        );
        if let Some(key) = wallet.wallet().withdrawal_key(w.payment) {
            println!("{:>3}  key {}", "", hex::encode(key));
        }
    }
    let lightning_error = lightning_error.map(|e| {
        anyhow::Error::from(e).context("withdrawals: the Lightning payments were not refreshed")
    });
    match (bridge_error, lightning_error) {
        // Both failed: one is returned, the other said before it.
        (Some(e), lightning_error) => {
            if let Some(lightning_error) = lightning_error {
                eprintln!("{lightning_error:#}");
            }
            Err(e)
        }
        (None, Some(e)) => Err(e),
        (None, None) => Ok(()),
    }
}

fn print_delivered(id: u64, delivered: &Delivered) {
    match delivered {
        Delivered::Courier => eprintln!("payment {id}: handed over to the courier"),
        Delivered::File(path) => {
            eprintln!("payment {id}: written to {}", path.display())
        }
        // The handoff alone on stdout, so `deliver <id> - > coin.proof` leaves
        // a file the recipient passes straight to `receive`.
        Delivered::Download(handoff) => println!("{handoff}"),
    }
}

async fn receive(
    wallet: &mut WalletService<NetworkProver>,
    proof: Option<&str>,
) -> anyhow::Result<()> {
    let origin = match proof {
        None => Origin::Courier,
        Some(proof) if std::path::Path::new(proof).is_file() => Origin::File(proof.into()),
        Some(proof) => {
            if proof.parse::<CoinCode>().is_ok() {
                return Err(Error::NeedsProof.into());
            }
            Origin::Direct(proof.parse()?)
        }
    };
    let pulled = matches!(origin, Origin::Courier);
    let receipts = if pulled {
        // Each pull's credits as they come, before any wait for the next.
        pull_courier(wallet, print_received).await?
    } else {
        let receipts = wallet.receive(origin).await?;
        print_received(wallet, &receipts);
        receipts
    };
    print_incoming(&mut std::io::stdout(), wallet.incoming())?;
    for failed in wallet.wallet().failed_incoming() {
        println!(
            "incoming {} failed: its sigil is not the first valid entry under its nullifier; \
             the sender can send it again (coin {failed})",
            failed.amount,
        );
    }
    if pulled {
        if wallet.ratchet_pending() {
            eprintln!(
                "incoming credits are waiting for this wallet's pending sigil to be ratcheted; \
                 run `glass wallet ratchet`"
            );
        }
        if receipts.received.is_empty()
            && wallet.incoming().next().is_none()
            && receipts.deferred == 0
        {
            // Nothing new only if every mailbox was checked; the warnings
            // below name the couriers whose mailboxes were not.
            if receipts.partial.is_empty() && receipts.unreachable.is_empty() {
                println!("nothing new at the courier");
            } else {
                println!("pull incomplete: nothing received from the mailboxes checked");
            }
        }
        if receipts.rejected > 0 {
            eprintln!(
                "skipped {} entries that can never be credited",
                receipts.rejected
            );
        }
        report_couriers(&receipts);
        if receipts.deferred > 0 {
            eprintln!("deferred {} entries for a later pull", receipts.deferred);
        }
    }
    Ok(())
}

/// Warn of the couriers a pull could not reach (those it left unfinished
/// were warned of by [`pull_courier`]), and say whether it checked every
/// mailbox: a command that reports finding nothing says so only then.
fn report_couriers(receipts: &Receipts) -> bool {
    for courier in &receipts.unreachable {
        eprintln!("warning: could not reach courier {courier}");
    }
    receipts.partial.is_empty() && receipts.unreachable.is_empty()
}

fn print_received(wallet: &WalletService<NetworkProver>, receipts: &Receipts) {
    for received in &receipts.received {
        println!(
            "received {}; balance is now {}",
            received.amount.0, received.balance.0
        );
        if let LedgerStateAdvance::Advanced { to, via } = received.ledger_state {
            println!(
                "  ledger state: advanced to root {} (via {via})",
                hex::encode(to.digest())
            );
        }
        if let Some(link) = wallet
            .explorer_url(&received.transfer)
            .or_else(|| received.transfer.txid.clone())
        {
            println!("  sender's publication: {link}");
        }
    }
}

/// How long [`pull_courier`] waits for a courier's budget to refill before
/// pulling again. A courier lets an address list 512 mailboxes at once and
/// refills 64 a second, so 4 s lists 256 more, eight requests of 32
/// mailboxes, without keeping an interactive command waiting long.
const LIST_REFILL_WAIT: Duration = Duration::from_secs(4);

/// How many waits in a row [`pull_courier`] makes for pulls that move no
/// courier on before it stops. 4 s refills more than one listing request,
/// so a courier refusing still after a wait is refusing for a reason of its
/// own (its budget shared with other wallets at this address, or a fetch
/// limit it keeps longer); three waits, 12 s, rides out a burst of those
/// without leaving a command hanging on a courier that will not answer.
const LIST_STALLED_WAITS: usize = 3;

/// What [`pull_courier`] does after a pull.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// Every courier has been pulled to its last mailbox in this run.
    Done,
    /// Wait [`LIST_REFILL_WAIT`] and pull again.
    Wait,
    /// Stop with couriers unfinished: [`LIST_STALLED_WAITS`] waits in a row
    /// moved none of them on.
    Stalled,
}

/// What one run of [`pull_courier`] knows of its couriers, from the pulls'
/// receipts alone. A courier never named unfinished ([`Receipts::partial`])
/// in this run never held it up, so only those named are followed. A pull
/// going on with unfinished couriers pulls those only, so each of them is
/// named again or has finished. One named and then pulled to its last
/// mailbox (named neither unfinished nor unreachable) is finished for the
/// run. A pull that moved no unfinished courier on is followed by a full
/// one, in which a finished courier starts from its first mailbox again: a
/// partial listing of it is then ignored, so that a courier with more
/// mailboxes than its budget, alternating partial and complete pulls beside
/// one that refuses every pull, neither keeps the run going nor counts as
/// progress. One named and then unreachable is neither: it no longer holds
/// the run up, being reported unreachable, but it has not finished, and a
/// later partial pull of it is followed again.
#[derive(Debug, Default)]
struct PullRun {
    /// Couriers pulled to their last mailbox in this run.
    finished: Vec<String>,
    /// Couriers the last pull left unfinished, none of them finished.
    unfinished: Vec<String>,
    /// Pulls in a row that moved no courier on.
    stalled: usize,
}

impl PullRun {
    /// Take the receipts of a pull and say what to do next. The pull made
    /// progress if a courier not finished in this run listed and worked
    /// through mailboxes or fetched entries (getting further within a
    /// mailbox, past entries that credit nothing), an unfinished courier
    /// finished, or it credited something.
    fn after(&mut self, receipts: &Receipts) -> Next {
        let named = |courier: &str| receipts.partial.iter().any(|p| p.courier == courier);
        let unreachable = |courier: &str| receipts.unreachable.iter().any(|u| u == courier);
        let finishing: Vec<String> = self
            .unfinished
            .iter()
            .filter(|c| !named(c) && !unreachable(c))
            .cloned()
            .collect();
        let listing = receipts
            .partial
            .iter()
            .any(|p| (p.listed > 0 || p.fetched > 0) && !self.finished.contains(&p.courier));
        let progress = !finishing.is_empty() || listing || !receipts.received.is_empty();
        self.finished.extend(finishing);
        self.unfinished = receipts
            .partial
            .iter()
            .map(|p| p.courier.clone())
            .filter(|c| !self.finished.contains(c))
            .collect();
        if self.unfinished.is_empty() {
            return Next::Done;
        }
        if progress {
            self.stalled = 0;
        } else {
            self.stalled += 1;
        }
        if self.stalled > LIST_STALLED_WAITS {
            Next::Stalled
        } else {
            Next::Wait
        }
    }

    /// Whether `courier` has been pulled to its last mailbox in this run.
    fn finished(&self, courier: &str) -> bool {
        self.finished.iter().any(|c| c == courier)
    }
}

/// Pull this wallet's courier mailboxes until every courier has been pulled
/// to its last mailbox, passing each pull's receipts to `each` as it lands.
/// A pull that a courier stopped before its last mailbox
/// ([`Receipts::partial`]: its budget of listed mailboxes or fetches spent,
/// say) is followed, after [`LIST_REFILL_WAIT`], by another on the same
/// service, which goes on from where that courier stopped: the position is
/// kept in the service's memory only, so one run finishes the listing,
/// however many mailboxes the wallet has. It pulls on until every courier
/// named unfinished has finished in this run ([`PullRun`]), and stops,
/// warning of the couriers left unfinished, after [`LIST_STALLED_WAITS`]
/// waits in a row that move none on. Returns the receipts of every pull
/// together (`partial` naming only the couriers that never finished in this
/// run), or the first error of any pull: the receipts of the pulls before it
/// have been passed to `each`, and what they took is saved.
/// The receipts of the pulls of one run so far, `total`, with those of the
/// next, `pull`. A pull going on with unfinished couriers pulls those only
/// ([`Receipts::pulled`]), so what it says of each courier stands for the
/// couriers it pulled alone: a courier stays unreachable until a later pull
/// pulls it and finds it neither unreachable nor unfinished, and one
/// unreachable on the later pull is added. `partial` is the later pull's
/// ([`pull_courier`] drops those finished in the run). The credits add up;
/// the count of pending coins is the later pull's.
fn merge_pulls(mut total: Receipts, pull: Receipts) -> Receipts {
    let pulled = |courier: &String| pull.pulled.contains(courier);
    let checked = |courier: &String| {
        pulled(courier)
            && !pull.unreachable.contains(courier)
            && !pull.partial.iter().any(|p| &p.courier == courier)
    };
    total.unreachable.retain(|courier| !checked(courier));
    for courier in &pull.unreachable {
        if !total.unreachable.contains(courier) {
            total.unreachable.push(courier.clone());
        }
    }
    for courier in &pull.pulled {
        if !total.pulled.contains(courier) {
            total.pulled.push(courier.clone());
        }
    }
    total.received.extend(pull.received);
    total.pending = pull.pending;
    total.rejected += pull.rejected;
    // An entry is taken by one pull, but a pending coin whose evidence is
    // not available yet is deferred by every pull, and counted in each.
    total.deferred += pull.deferred;
    total.partial = pull.partial;
    total
}

async fn pull_courier(
    wallet: &mut WalletService<NetworkProver>,
    mut each: impl FnMut(&WalletService<NetworkProver>, &Receipts),
) -> Result<Receipts, Error> {
    let mut total: Option<Receipts> = None;
    let mut run = PullRun::default();
    loop {
        let receipts = wallet.receive(Origin::Courier).await?;
        each(wallet, &receipts);
        let next = run.after(&receipts);
        let merged = match total.take() {
            None => receipts,
            Some(total) => merge_pulls(total, receipts),
        };
        let total = total.insert(merged);
        // A courier that finished in this run was pulled to the end.
        total.partial.retain(|p| !run.finished(&p.courier));
        match next {
            Next::Done => break,
            Next::Stalled => {
                for p in &total.partial {
                    eprintln!(
                        "warning: courier {} kept stopping this wallet's pulls (a rate limit, say); \
                         the rest of its mailboxes were not pulled",
                        p.courier
                    );
                }
                break;
            }
            Next::Wait => {}
        }
        eprintln!(
            "a courier limited how much this wallet pulls at once; \
             waiting {} s to pull the rest",
            LIST_REFILL_WAIT.as_secs()
        );
        tokio::time::sleep(LIST_REFILL_WAIT).await;
    }
    Ok(total.expect("the loop ends only after a pull kept in `total`"))
}

fn print_incoming(
    out: &mut impl Write,
    incoming: impl IntoIterator<Item = Incoming>,
) -> std::io::Result<()> {
    let mut seen = std::collections::HashSet::new();
    for candidate in incoming {
        if seen.insert(candidate.code.identifier) {
            writeln!(
                out,
                "incoming {} pending its sender's publication (preconfirmed, not in the balance)",
                candidate.code.amount,
            )?;
        }
    }
    Ok(())
}

fn parse_validator(s: &str) -> anyhow::Result<glass_core::xmss::PublicKey> {
    const WHAT: &str = "the validator's service key (--validator, else [validator] service_key) \
                        must be its 49-byte public key in hex";
    let bytes = hex::decode(s.trim()).context(WHAT)?;
    glass_core::xmss::PublicKey::from_bytes(&bytes).map_err(|e| anyhow::anyhow!("{WHAT}: {e}"))
}

fn parse_key(flag: &str, s: &str) -> anyhow::Result<XOnlyPublicKey> {
    let bytes: [u8; 32] = hex::decode(s.trim())
        .with_context(|| format!("{flag} must be hex"))?
        .try_into()
        .map_err(|_| anyhow::anyhow!("{flag} must be 32 bytes (64 hex chars)"))?;
    XOnlyPublicKey::from_slice(&bytes)
        .with_context(|| format!("{flag} is not a valid x-only public key"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_wallet::request::PaymentRequest;
    use glass_wallet::service::PartialPull;

    fn partial(courier: &str, listed: usize) -> PartialPull {
        PartialPull {
            courier: courier.into(),
            listed,
            fetched: 0,
        }
    }

    fn pulled(partial: Vec<PartialPull>, unreachable: &[&str]) -> Receipts {
        Receipts {
            partial,
            unreachable: unreachable.iter().map(|u| u.to_string()).collect(),
            ..Receipts::default()
        }
    }

    /// A courier larger than its budget is pulled to its end over several
    /// pulls, each moving it on; a courier refusing every pull stops the
    /// run after the stalled waits.
    #[test]
    fn a_run_follows_one_courier_to_its_end_or_stops_when_stalled() {
        let mut run = PullRun::default();
        assert_eq!(run.after(&pulled(vec![partial("a", 512)], &[])), Next::Wait);
        assert_eq!(run.after(&pulled(vec![partial("a", 256)], &[])), Next::Wait);
        assert_eq!(run.after(&pulled(vec![], &[])), Next::Done);

        let mut run = PullRun::default();
        for _ in 0..LIST_STALLED_WAITS {
            assert_eq!(run.after(&pulled(vec![partial("a", 0)], &[])), Next::Wait);
        }
        assert_eq!(
            run.after(&pulled(vec![partial("a", 0)], &[])),
            Next::Stalled
        );
    }

    /// A courier unreachable on one pull stays unreachable while later
    /// pulls do not pull it, and is cleared once one pulls it and finds it
    /// reachable and finished; one unreachable on a later pull is added.
    #[test]
    fn merged_pulls_keep_an_outage_until_the_courier_is_checked() {
        let names = |couriers: &[&str]| couriers.iter().map(|c| c.to_string()).collect();
        let pull = |pulled_: &[&str], partial_: Vec<PartialPull>, unreachable: &[&str]| Receipts {
            pulled: names(pulled_),
            ..pulled(partial_, unreachable)
        };
        let first = pull(&["a", "b"], vec![partial("b", 0)], &["a"]);
        // Going on with B only, which finishes: A was not checked.
        let total = merge_pulls(first, pull(&["b"], vec![], &[]));
        assert_eq!(total.unreachable, ["a"]);
        assert!(total.partial.is_empty());
        // Pulled again and unfinished: still not checked to its end.
        let total = merge_pulls(total, pull(&["a"], vec![partial("a", 3)], &[]));
        assert_eq!(total.unreachable, ["a"]);
        // Pulled to its end: checked. B down on that pull is added.
        let total = merge_pulls(total, pull(&["a", "b"], vec![], &["b"]));
        assert_eq!(total.unreachable, ["b"]);
        assert_eq!(total.pulled, ["a", "b"]);
    }

    /// A pull that gets further within one mailbox, fetching entries that
    /// credit nothing, moves the run on as much as one listing mailboxes.
    #[test]
    fn fetching_within_a_mailbox_is_progress() {
        let within = PartialPull {
            fetched: 3,
            ..partial("a", 0)
        };
        let mut run = PullRun::default();
        for _ in 0..2 * LIST_STALLED_WAITS {
            assert_eq!(run.after(&pulled(vec![within.clone()], &[])), Next::Wait);
        }
        assert_eq!(run.stalled, 0);
        assert_eq!(run.after(&pulled(vec![], &[])), Next::Done);
    }

    /// A courier that finished in the run and starts over, listing partway
    /// again, neither keeps the run going nor counts as progress: beside a
    /// courier refusing every pull, the run stops after the stalled waits
    /// though the first alternates between partial and complete pulls.
    #[test]
    fn a_finished_courier_starting_over_does_not_keep_the_run_going() {
        let mut run = PullRun::default();
        let mut pulls = 0;
        let next = loop {
            let a = if pulls % 2 == 0 {
                vec![partial("a", 512)]
            } else {
                vec![]
            };
            pulls += 1;
            let next = run.after(&pulled([a, vec![partial("b", 0)]].concat(), &[]));
            if next != Next::Wait {
                break next;
            }
            assert!(pulls < 100, "the run never ends");
        };
        assert_eq!(next, Next::Stalled);
        assert!(run.finished("a") && !run.finished("b"));
        // A's partial pull and its finishing moved the run on; then three
        // stalled waits and the pull after them.
        assert_eq!(pulls, 2 + LIST_STALLED_WAITS + 1);

        // Once A finished, B alone holds the run up: B finishing ends it,
        // whatever A does.
        let mut run = PullRun::default();
        run.after(&pulled(vec![partial("a", 512), partial("b", 0)], &[]));
        run.after(&pulled(vec![partial("b", 0)], &[]));
        assert_eq!(run.after(&pulled(vec![partial("a", 512)], &[])), Next::Done);
    }

    /// A courier left unfinished and then unreachable no longer holds the
    /// run up, and has not finished.
    #[test]
    fn an_unreachable_courier_does_not_hold_the_run_up() {
        let mut run = PullRun::default();
        run.after(&pulled(vec![partial("a", 0), partial("b", 32)], &[]));
        assert_eq!(
            run.after(&pulled(vec![partial("b", 32)], &["a"])),
            Next::Wait
        );
        assert!(!run.finished("a"));
        assert_eq!(run.after(&pulled(vec![], &[])), Next::Done);
        assert!(run.finished("b") && !run.finished("a"));
    }

    #[test]
    fn bridges_compare_but_for_trailing_slashes() {
        assert!(same_bridge("http://a:1", "http://a:1/"));
        assert!(same_bridge("http://a:1//", "http://a:1"));
        assert!(!same_bridge("http://a:1", "http://a:2"));
        assert!(!same_bridge("http://a:1/x", "http://a:1"));
    }

    /// A wallet on the network of a `da = "bitcoin"` config writes and
    /// reads mainnet requests (`scsv1…`), as the node's mainnet clients do,
    /// and checks mainnet addresses.
    #[test]
    fn bitcoin_uses_mainnet_requests_and_addresses() {
        #[derive(clap::Parser)]
        struct Args {
            #[command(flatten)]
            network: NetworkArgs,
        }
        let args = <Args as clap::Parser>::try_parse_from(["wallet"]).unwrap();
        let file = Config {
            da: Some("bitcoin".into()),
            ..Config::default()
        };
        let network = args.network.network(&file).unwrap();
        assert_eq!(network.chain, Chain::Main);
        // A public test service key is no mainnet validator; off mainnet it is.
        let pinned = |da: &str| {
            let mut file = Config {
                da: Some(da.into()),
                ..Config::default()
            };
            file.validator.service_key = Some("b0".repeat(49));
            <Args as clap::Parser>::try_parse_from(["wallet"])
                .unwrap()
                .network
                .network(&file)
        };
        assert!(pinned("regtest").is_ok());
        let refused = pinned("bitcoin").unwrap_err().to_string();
        assert!(refused.contains("public test key"), "{refused}");
        let seed = glass_core::resource::id::IDSeed([0x11; 32]);
        let opening = glass_core::resource::id::MailboxOpening {
            key: seed.mailbox_key(0).derive_pubkey(),
            binding: [0x22; 32],
        };
        let request = PaymentRequest::new(network.chain, network.id(), opening, [0; 16])
            .signed(&seed.mailbox_key(0))
            .unwrap()
            .encode()
            .unwrap();
        assert!(request.starts_with("scsv1"), "{request}");
        assert!(PaymentRequest::parse(&request, Chain::Main, network.id()).is_ok());
        assert!(PaymentRequest::parse(&request, Chain::Local, network.id()).is_err());
        assert_eq!(
            withdrawal_network(file.da.as_deref(), network.chain),
            Some(L1Network::Bitcoin)
        );
    }

    #[test]
    fn request_prefix_courier_lists_and_withdrawal_addresses_agree_with_the_da_chain() {
        for (da, chain, l1) in [
            ("bitcoin", Chain::Main, Some(L1Network::Bitcoin)),
            ("mutinynet", Chain::Test, Some(L1Network::Signet)),
            ("regtest", Chain::Test, Some(L1Network::Regtest)),
            ("memory", Chain::Local, None),
        ] {
            check_da_chain(da, chain, l1);
        }
    }

    fn check_da_chain(da: &str, chain: Chain, l1: Option<L1Network>) {
        #[derive(clap::Parser)]
        struct Args {
            #[command(flatten)]
            network: NetworkArgs,
        }
        let args = <Args as clap::Parser>::try_parse_from(["wallet"]).unwrap();
        let file = Config {
            da: Some(da.into()),
            ..Config::default()
        };
        let network = args.network.network(&file).unwrap();
        assert_eq!(network.chain, chain);
        assert_eq!(glass_node::courier::hrp_for_da(da), chain.hrp());
        let seed = glass_core::resource::id::IDSeed([0x11; 32]);
        let opening = glass_core::resource::id::MailboxOpening {
            key: seed.mailbox_key(0).derive_pubkey(),
            binding: [0x22; 32],
        };
        let request = PaymentRequest::new(network.chain, network.id(), opening, [0; 16])
            .signed(&seed.mailbox_key(0))
            .unwrap()
            .encode()
            .unwrap();
        assert!(request.starts_with(&format!("{}1", chain.hrp())));
        for other in [Chain::Main, Chain::Test, Chain::Local] {
            assert_eq!(
                PaymentRequest::parse(&request, other, network.id()).is_ok(),
                other == chain
            );
        }
        let expected = withdrawal_network(file.da.as_deref(), network.chain);
        assert_eq!(expected, l1);
        let pair = bitcoin::secp256k1::Keypair::from_secret_key(
            bitcoin::secp256k1::SECP256K1,
            &bitcoin::secp256k1::SecretKey::from_slice(&[7; 32]).unwrap(),
        );
        for chain in [L1Network::Bitcoin, L1Network::Signet, L1Network::Regtest] {
            let address = bitcoin::Address::p2tr(
                bitcoin::secp256k1::SECP256K1,
                pair.x_only_public_key().0,
                None,
                chain,
            );
            assert_eq!(
                script_of_address(&address.to_string(), expected).is_ok(),
                l1.is_none_or(|required| chain == required)
            );
        }
    }

    #[test]
    fn incoming_output_shows_one_payment_per_coin_identifier() {
        let candidate = |identifier, amount| Incoming {
            code: CoinCode {
                identifier: [identifier; 32],
                recipient: [9; 32],
                amount,
            },
            nullifier: glass_core::claim::sigil::Nullifier::RESERVED,
            posted_at: None,
        };
        let mut out = Vec::new();
        print_incoming(
            &mut out,
            [
                candidate(1, 3),
                candidate(1, 3),
                candidate(2, 3),
                candidate(3, 5),
            ],
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.lines().count(), 3);
        assert_eq!(
            out.lines()
                .filter(|line| line.starts_with("incoming 3 "))
                .count(),
            2
        );
        assert_eq!(
            out.lines()
                .filter(|line| line.starts_with("incoming 5 "))
                .count(),
            1
        );
    }
}

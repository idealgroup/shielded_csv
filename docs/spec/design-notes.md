# Shielded CSV Design Specification

> - Meet: https://meet.jit.si/DearSandwichesNoticeFurthermore
> - Timeline: https://hackmd.io/@liameagen/rk4qVTUNMl
> - "Camera-ready" version: https://hackmd.io/@therealyingtong/sheaf-protocol-spec/edit

> Notes Aug 10
> - Luckylee: 
> - Robin: 
> - Austrian Lukas:
> - To Discuss:
>    - More about wallet UI/UX
>    - Impossible problem of nice sending
>      - Other protocols (RGB or Taproot Assets?) use a server
>      - Can we use the vRPC to communicate on behalf of clients?
>      - Use Iroh/Nym to communicate P2P clients
>      - Use a "bad" UX of sending images in signal/whatsapp?
>    - Disambiguate Ledger Commitment/"The Accumulator"
>    - Unified API
>    - Scheduling
>      - NAME!!!!!!!!
>      - Protocol call 
>      - is the calendar invite messed up? :-( 
>      - should we move meetings to Tuesday, to deconflict with ZKP BTC standards working group

> plastic coin
> libcoin (huh???)
> sheaf (too abstract? confusing? backup?)
> something related mushrooms?
> fiber coin
> dumbass coin
> coinpliance / compcoin 
> obsequious coin (combine somehow)
> serendipity / serenity coin
> nocoin / uncoin 
> Paracoin
> **Glass Coins** / Glass Network / Glass Protocol / Glass Layer / Glassline / [Glassnode](https://x.com/glassnode) / Glassmark / Glass Fiber
> **Coinish**
> **Glassy**
> Opticoins

This document outlines the architecture, protocol, and relations involved in a minimum viable version of the Shielded CSV protocol. It black-boxes implementation details of cryptographic primitives, such as accumulators and zk-SNARKs.

### Options for communicating proofs
* Send an image in e.g. signal and open in app
    * bad ux
    * can we make it better?
* Centralized server handles mailboxes
    * Loses privacy
    * Maybe users can connect via Tor?
    * Can we use PIR?
* Nostr
    * Apparently the same as centralized server
* Custom signal client in our app
    * Does this leak privacy?
    * Can we do this??
* P2P messaging (Pears (pears.com), Keet.io)
    * Exists in iPhone AppStore
    * How private?
    * Do they drain battery and bandwidth?
* Nym
    * Apparently supports store and forward
    * Is quite private
* Whatever tachyon is doing
    * Maybe they just send private key
    * This won't work for us
* Our own mempool
    * How will light clients query privately?
    * PIR?
    * Download everything? 

## Architecture
### Consensus layers
```
			Shielded CSV
		       /	    \
		      /		     \
	    multisig bridge       publisher
		    /                  \
		   /                    \
               L1 BTC              DA layer
```
- **Shielded CSV**: maintains accumulator of valid sigils + signatures, provides non-inclusion guarantee of nullifiers over the most recent `B` blocks
- **Multisig bridge**: handles deposits and withdraws for L1 BTC
- **L1 BTC**: native BTC asset
- **Data availability (DA) layer (Signet/Mutinynet)**: a centralised block producer who signs blocks; this is where sigil bundles are posted by publishers
	- Mutinynet
		- ~30s block time
		- easy setup with either esplora or an RPC node
		- Relays non standard Taproot annex tx (e.g. https://mutinynet.com/tx/37075bd0907d7cf5ae71c66206fa9cea52fc4046411e80033ade320a9e28f3bd)
		- does not fork at all :-)

### Nodes

#### Unpermissioned
- **Light client (phone)**:
	- State: plaintext account state
	- Requests:
		- non-inclusion proof from vRPC
		- signed state root from validator
		- coin proof from sender
	- Serves: coin proof to receiver
- **Full node**: verifies correctness of state
	- State:
	    - MMR of valid shielded CSV state, according to the protocol rules
            - validates sigil signatures
            - maintains nullifiers for past `B` nullifier-bearing blocks, enforces non-inclusion against these blocks
        - SMT of recent sigils (or equivalent efficient data structure for non-inclusion proofs)
	- Requests: reads the DA layer
	- Serves: state root 
- **vRPC**: needed for non-inclusion proof for sigils older than `B` blocks
	- State: some efficient data structure (e.g. SMT) over recent sigils
	- Requests: MMR from the full node
	- Serves: non-inclusion proofs of a client's nullifier relative to SMT
- **Archival nodes**:
	- State: maintains all sigils (but not signatures) since the history of time.
	- Serves: non-inclusion proofs for old nullifiers

#### Permissioned
In the first iteration of shielded CSV, the publisher and validator will be the same party.

- **Publisher**: writes sigils and signatures to DA layer; aggregates fee proofs to claim fees client-side; provides preconfirmations
- **Validator**: does everything a full node does, and additionally signs the state root per DA block
	- NB: in the unpermissioned version of the protocol, the validator signature will be replaced by a chain state proof

## Protocol
### Payment flow
1. Sender downloads non-inclusion proof for their sigil from vRPC
2. Sender sends coin proof (which includes non-inclusion proof) to receiver
3. Receiver downloads inclusion proof after sender's sigil is published
4. Receiver ingests coin

### Fees
Each sigil is accompanied by a fee proof. The publisher aggregates fee proofs by proving inclusion of sigils in valid shielded CSV block.

## Data structures
### Account
* `id`: Long-lived account identifier
* `privkey`: Ephemeral private key
* `next_privkey`: The ephemeral private key that will be used in the next finalisation
* `balance`: The total value held by this account, must be positive.
* `latestLedgerAccumulator`: The latest ledger state that this account is aware of.
* `finalisedLedgerAccumulator`: The ledger state in which this account was finalised.
* `incomingCoinAccumulator`: {(`coinID`, (time, amount))}
    * Supports proving non-inclusion by `coinID`
* `outgoingCoins`: a list of unfinalised outgoing coins {(`coinID`, (time, amount))}
* `finalisedOutgoingCoinAccumulator`
    * Supports proving inclusion by `coinID`
    * Supports rewinding by time
    * Time represented by ledger commitment?
    * Time is set on account finalization
	* at finalisation, move coins from `outgoingCoins` into this accumulator

#### ID
`(randomSeed, ledgerAccumulator)`: A pair of a random seed for the account and a ledger accumulator.

The ledger commitment ensures the account cannot have been created earlier than this point in the ledger. The pair must be unique per-account. Used to deterministically derive the first nullifier. We must be able to prove non-inclusion of the first nullifier in the chain.

Identity must be proven unique with regard to block height/hash; otherwise, the same identity can be instantiated multiple times at different block heights (since global uniqueness is not guaranteed by consensus).

> Can it be derived from existing randomness?

#### Address
A commitment to an account ID, which coins can be sent to. Can have multiple diversified addresses for the same ID. Commitment can be blinded for recipient privacy.

#### Coin
* `coinID`
    * Construction does not need to be checked by the circuit
    * Should we specify how it needs to be constructed?
* `amount`: Value held by the coin
* `ledgerAccumulator`:
    * This is a ledger state which contains the finalization for the account which produced the coin
* `recipient`: `Address` of the recipient
* `memo`:
    * Stores other information related to the transaction (for example sender identity).

### Ledger
An append-only ledger of transactions which enforces that each transaction has a unique nullifier over some bound $B$ of historical nullifiers.

#### Sigil bundle
A bundle of sigils, each annotated with the ID of the publisher who submitted it

#### Sigil
* $(P, \textsf{H}(\textsf{sig}, \textsf{cm}(\sigma)))$
    * $P$: Nullifier
    * $\sigma$: Account state commitment
    * $\textsf{sig}$: Signature
* Ledger state commitment (anchor)

#### Nullifier
Must be deterministically derived from current account state in a second-preimage resistant manner (to prevent Faerie-Gold attacks).

#### Signature
Used to check the validity of Transactions before putting them on-chain. Constitutes proof of authority to transition the state.

### Inclusion proof accumulator
>   - The Merkle Mountain Belt https://arxiv.org/pdf/2511.13582
>   - Asynchronous Merkle Trees https://arxiv.org/abs/2311.17441

MMR of valid (sigil, publisher) tuples for the entire history, maintained by consensus, append-only
- Description of MMR
    - How to append
    - How to insert
    - How to prove one tree is a prefix

### Non-inclusion proof accumulator
> efficient data structures for non-inclusion proofs

SMT of last $B$ blocks, maintained by consensus, push new sigils and pop old sigils

- Description of SMT
    - How to insert
    - How to delete
    - How to prove (non)inclusion

## Relations

### State transitions
Each of these state transitions corresponds to a relation in the non-uniform PCD.

0. **Genesis**
The genesis account does not require any on-chain publication of data; in other words, it is created locally and can receive incoming coins prior to its on-chain finalisation.

	- Public inputs/outputs:
		- genesis account state: a blank account with all fields initialised to be blank
	- Private inputs:
		- random `seed`
		- `ledger`
	- Constraints:
		- compute ID `id = (seed, com(ledger))`
		- Update `latestLedgerAccumulator` to `ledger`
		- Update `finalisedLedgerAccumulator` to `ledger`
		- Constrain initial balance to be zero
		- compute ephemeral privkey `gen_privkey = H(id)`
		- pick random ephemeral privkey for finalised state `next_privkey`
		- outputs a valid account state

1. **Initialise account**

> **Avoiding Scalar Mul**
> $\sigma$ includes $P, R, x, y$ which we claim satisfy $P = x G$ and $R = y G$
> Publish *some* signature $\textsf{sig}$ using public key $P$ over $\textsf{cm}(\sigma)$
> Sigil $\tau = (P, \textsf{cm}(\sigma))$
> 
> In the finalization, we have as private input $\textsf{sig} = (R, s)$ from DA layer
> We verify the signature uses public key $P$ and nonce $R$ and is over message $\textsf{cm}(\sigma)$
> We know the $\textsf{sig}$ is valid because it is in ledger accumulator
> We know that $x, y$ were included in the signature FS
> We check that $y + e x = s \pmod r$ where $s$ from signature, $e = h(P, R, \textsf{cm}(\sigma))$ and $r$ is curve order
> We know from signature validity $R + e P = s G$
> From sigma protocol, this means $x, y$ are dlogs of $P, R$ wrt $G$
> 
> We must prove to the publisher that this signature is the correct signature to nullify your account. 

- Public inputs:
- Private inputs:
	- `seed`
	- account
	- sigil = $(P, \textsf(\sigma), \textsf{sig})$
	- `sig = (R, s)` Schnorr signature using public key $P$ and nonce $R$ over message $\textsf{cm}(\sigma)$
	- `x`, `y`, where $[x]G = P$, $[y]G = R$
- Constraints:
	- constrain $x$ = `gen_privkey = H(id)`
	- constrain $y + e x = s \pmod r$ where $s$ from signature, $e = h(P, R, \textsf{cm}(\sigma))$ and $r$ is curve order

2. **Update accumulator**
Update the account's local copy of the global accumulator. This is used for receiving coins. This update can happen at any arbitrary time, including when receiving a coin proof, and after finalisation of an account state.
	- Public inputs: *account state commitment?*
	- Private inputs:
		- newer accumulator
		- account
	- Constraints:
		* Account accumulator must be in the history of newer accumulator
		* Set account accumulator to newer accumulator

3. **Finalize**
	- Public inputs:
	- Private inputs:
		- vRPC non-inclusion proof of nullifier
		- inclusion proof of account state commitment
		- blinding value used in account state commitment
		- account
	- Constraints:
		* Recursively verify vRPC proof
		* Recursively verify inclusion proof
		* State commitment is consistent with current account and blinding value
		* Update `finalisedLedgerAccumulator`
    	* Update ephemeral private key? Does this actually needs to ever be checked?
    	* Move coins from `outgoingCoinAccumulator` to `finalisedOutgoingCoinAccumulator`, and set the coin times

4. **Update incoming coin accumulator**
	- Public inputs:
	- Private inputs:
		- account
		- incoming coin
		- incoming coin proof
	- Constraints:
		* Verify incoming coin proof
		* Verify recipient
			* Address belongs to current account
			* [if publisher] This account posted the transaction and can claim fee
		* Update balance
		* Add `(coin-id, time, amount)` to incoming coin tree
			* We need to know the time the coin was created in order to know if we need to roll back. Technically could be some time after creation, but in that case could become unspendable and sent.

5. **Update outgoing coin accumulator**
	- Public inputs:
	- Private inputs:
		- account
		- recipient
	- Constraints:
		* Check balance is large enough to produce coin
		* Update balance
		* Add new outgoing coin to `outgoingCoinsAccumulator`
			* We can only set the time of the outgoing coin *after* we finalize

### Non-inclusion proofs
> Non-inclusion proofs from the verifiable RPC could be added at publishing time by the publisher

> TODO Explain the non-inclusion proof flow: 
> * non-inclusion up to time $t$
> * inclusion at time $t'$
> * $t' - t < B$

#### Query over current $B$ blocks
- prove non-inclusion of users’ nullifier in SMT that is maintained by consensus

#### Future queries (subscription model)
- constructs data structure over the most recent nullifiers
- needs to prove inclusion of nullifiers in SMT [updateable per block]
- compute non-inclusion proof of a given nullifier over a desired range [updateable per block]
- how to achieve updateable proofs: recursively verify proofs from previous block, only generate new proofs for current block
    - only limited to the range of blocks provided by the vRPC

### Inclusion proofs
Inclusion of account state commitment in ledger accumulator

### Coin proofs
- inclusion of coin in valid account's `finalisedOutgoingCoins` accumulator

### Fee proofs
- account nullifier is consistent with sigil
- signature is valid

----------------------------------------------------

## Demo design goals
- Clients should be stateless
- Full nodes only need to keep $O(1)$ space; the last B-blocks and associated metadata
- vRPC should be able to update a non-inclusion proof using state maintainted by a full node. i.e. $O(1)$ space
- We want to balance cost to consensus to construct the data structures and cost for vRPC to make proofs against the data structures
    - Constructing a proof of SMT from MMR too expensive
    - Maintaining SMT over whole history too expensive
    - Current solution: keep track of merklized sorted list of nullifiers from last B-blocks (in an SMT?) as part of consensus
- Problem statement: we want to be able to construct a transaction that will be accepted by consensus within a certain time frame that is tunable.
    - This is to avoid the problem of needing to update your tx proof every block
    - Basically analogous to "anchors" in zcash. same thing in monero but idk what it is called
    - Why not epochs
        - Boundary issues complicate the protocol
        - Rolling epoch simpler
        - Unclear benefit
            - Can use different nullifiers per epoch, but why?
    - Solution:
        - Consensus maintains:
            - Data structure for proving inclusion
                - Insertion order MMR of all nullifiers in chain that are valid as per consensus rules
                - Could also use SMT for this?
            - Data structure for proving non-inclusion in last $B$ blocks
                - A sorted, merklized data structure (SMT?) containing all recent valid nullifiers (i.e. in the last $B$ blocks)
            - A tree of all the non-inclusion proof data structures (SMTs). Can instantiate in different ways
                - Tree of all old states
                - Something else?
- vRPC does all the inclusion/non-inclusion proofs in the demo and keeps the entire history

> Why we want non-inclusion proof service
> - We want the client to be stateless, this follows from using proof services (be it inclusion or non-inclusion proofs); non-inclusion proof is not significantly more complicated
> - In the case of inclusion proofs, validators cannot prune state; in the case of non-inclusion proofs, validators can prune state
> - Tradeoffs:
>     - Inclusion proof case:
>         - Cost for consensus is "high" because they need to maintain all the state to insert into the global SMT
>         - Cost for vRPC is "moderate" because they do inclusion in a large tree, so they need to maintain the whole tree and prove hashes
>     - Non-inclusion proof case:
>         - Cost for consensus is very low, only check over small history
>         - Cost for vRPC for non-inclusion proofs over recent past is low because the set of nullifiers is small. This means they don't need old state and accumulator is smaller
>         - Cost for vRPC for old non-inclusion proofs is very high because they need to repeat non-inclusion over large history

### Security
- easily rewindable account
	- All incoming and outgoing notes must have a time
	- Amount must be recorded with time to support rewinding
- double-spend detection and prevention
	- Detection for preconfs

### Efficiency
- ledger:
	- high throughput
	- stateless validators
- client:
	- easily provable on phones
	- fast and low-memory proof system
	- oblivious syncing service for non-inclusion proof (no need for phone to download ledger state)
	- small proofs (< 100kb)
- verifiable RPC (vRPC):
	- Want to avoid making non-inclusion proof over entire blockchain; 

### Clients / UX
- non-interactive payments i.e. sender need only know recipient's address
- pay to uninitialised account
- batch arbitrary number of state transitions prior to an on-chain action
- preconfs (slashable?)
- Tap-to-pay flow (sender offline, recipient online)
	1. Sender proves non-inclusion up until time $t$
	2. Recipient/sender/publisher proves inclusion at time t'
	3. Chain checks uniqueness within $\Delta$. This means that if $t' - t < \Delta$ the nullifier was unique up until it was included.
	4. Recipient/sender/publisher can also "extend" non-inclusion proof if the nullifier was not published in time

> - Should recipients construct non-incl proof
>     - Pros:
>         - similar to publisher
>         - lighter for sender
>         - two-round UX, need to wait for inclusion and then create coin
>         - works when sender is offline but recipient is online (like in tap-to-pay)
>     - Cons:
>         - shifts work to recipient
>         - recipient must do more work than sender because they don't know the nullifier in advance
>         - leaks information to recipient about sender account, specifically that the sender has not done a state transition for a while 

### from Light
- "delayed" tx execution
	- Vaults/timelocks
- account recovery
- account abstraction
	- Many different things this could mean
	- He wants accounts that can do function calls

## Future work
- removing permissioned validator: in the unpermissioned version of the protocol, the validator signature will be replaced by a chain state proof
- post-quantum nullifiers e.g. EcoSign
	- Post-quantum money theft/supply comes from proof system, i.e. cannot create new money
	- Post-quantum faerie gold comes from nullifier scheme
- BTC-collateralised flatcoin
- Lean / formal verification
- dealing with chain forking
- more efficient way to pay publisher fees :-)
    - current solution (expensive): publisher aggregates fee proofs, one per sigil  

### Ledger forking
[Austrian Lukas is interested in working on this]
We must be able to "move" an account from one ledger state to a forked ledger state easily. We must prove that in the presence of multiple forks this always results in a globally valid state for all accounts in the system.

## References
- Luckylee' ZKCoins specification: https://hackmd.io/@LucidLuckylee/ZKCoins_Specification
- Sureshot implementation: https://github.com/idealgroup/shielded_csv


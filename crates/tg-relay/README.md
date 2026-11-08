# glass-tg-relay

The Telegram wallet's relay bot ([docs/telegram-wallet.md](../../docs/telegram-wallet.md)):
a mailbox of sealed messages between Mini Apps, notifications, and Telegram's
contact picker. It holds no wallet key, request, amount or address.

## Running it

1. Create a bot with [@BotFather](https://t.me/BotFather) and keep its token in
   a file readable only by the service (never in the repository or a log).
2. Serve the Mini App over HTTPS: `npm run build:telegram -- --relay
   https://<host>/tg-relay --bot https://t.me/<bot>` in `web/`, then put
   `web/dist-telegram/` behind your web server.
3. Run the bot, reachable from the Mini App's origin (here behind a reverse
   proxy at `/tg-relay/`):

   ```sh
   glass-tg-relay --token-file /etc/glasscoins/tg-bot-token \
     --app-url https://<host>/telegram/ \
     --allow-origin https://<host> \
     --listen 127.0.0.1:8150 \
     --data /var/lib/glasscoins/tg-relay.json
   ```

   It sets the bot's menu button to open the Mini App and answers `/start`
   with an Open wallet button.

The mailboxes file holds sealed messages until their recipients' apps collect
them; it is written with mode 0600.

## Tests

`cargo test -p glass-tg-relay` checks initData verification and the mailbox
store; `web/test/telegram.test.mjs` runs the bot against a fake Bot API with
two Mini Apps.

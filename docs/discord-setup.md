# Discord setup

Create the application in the [Discord Developer Portal](https://discord.com/developers/applications). The [README](../README.md) has the overview and the Compose quick start.

1. Click **New Application**, name it, and create it.
2. Open **Bot**. If Discord asks, add a bot user. Click **Reset Token**, copy the token, and put it in `DISCORD_TOKEN`. Treat the token like a password.
3. On the same **Bot** page, under **Privileged Gateway Intents**, enable **Message Content Intent** and save. Husk reads @mention text; without this intent the message body arrives empty. **Server Members Intent** is optional. Turn it on if you want `/server-tools` to list members and resolve people by nickname, global display name, or username. Exact user ID and mention lookups work without it. Husk does not request `GUILD_MEMBERS` on gateway connect, so leaving the toggle off does not prevent login. Leave **Bot Permissions** on this tab blank. Those checkboxes only compute a permissions integer; they do not grant anything on a server.
4. Open **OAuth2 → URL Generator**. Select the scopes **`bot`** and **`applications.commands`**.
5. Under **Bot Permissions**, select:
   - **View Channels**
   - **Send Messages**
   - **Create Public Threads**
   - **Send Messages in Threads**
   - **Read Message History**
   - **Manage Threads** — `/remember` archives the thread after committing it
   - **Use Application Commands**
6. Copy the generated URL, open it in a browser, pick a server, and authorize. The account that invites the bot needs **Manage Server** on that guild.

A single Husk instance can be invited to and serve multiple Discord servers simultaneously. Each guild has its own threads, memory scope, and per-guild integration settings. `PERSONA` and the lexicon file are instance-wide.

## Discord permissions

The invite list above is the baseline. Optional bits for `/server-tools`, moderation, invites, polls, and scheduled events, and how integration tools use View Channel and Send Messages, are in [Configuration](configuration.md#discord-permissions). What the server tools can change is in [Discord server tools](discord-tools.md).

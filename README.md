# Raspberry Pi 3 info screen
This is a personal setup that I use at home, with my Raspberry Pi 3(OS: Raspberry Pi OS (64-bit)) and my display with 1024x600, to get some info we need on a day-to-day basis.
Dashboard refresh interval is 2 minute

![img.png](img.png)

### Prerequisites
### Rust and Cargo
Install Rust/Cargo with [rustup](https://rust-lang.org/tools/install/) if needed. The minimum Rust version id declared in [Cargo.toml](Cargo.toml#L5)

Verify Rust and Cargo are installed:

```bash
rustc --version
cargo --version
```

#### Google Calendar setup
1. For a single authorizing account, sign in with the Google Account that can read your calendar and use [Google's Personal mode onboarding](https://support.google.com/cloud/answer/15544987?hl=en) to create a **Personal** project and a **Web application** OAuth client. Only the account that creates the app can authorize it. If multiple accounts need to authorize, use an **External** project instead.
2. Enable the Google Calendar API in that project.
3. When configuring the OAuth consent screen, add the app's Calendar read-only scope (`https://www.googleapis.com/auth/calendar.readonly`) under **Google Auth Platform > Data Access**. For an **External** app in **Testing**, add the authorizing Google Account under **Audience > Test users**. Google expires Calendar refresh tokens seven days after consent in Testing; this limit does not apply to Personal mode.
4. Create an OAuth client of type **Web application**, or use the Web application client created during Personal mode onboarding. No API key is used by this application.
5. Register the exact `GOOGLE_REDIRECT_URI` as an **authorized redirect URI**, not as a JavaScript origin. If the browser runs on the Pi, use `http://localhost:8080` for the dashboard and register `http://localhost:8080/oauth/callback`. For remote access, serve the dashboard through an HTTPS reverse proxy using a hostname, not a bare LAN IP, and set `GOOGLE_REDIRECT_URI` to the full HTTPS `/oauth/callback` URL on that same origin.
6. Set `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET` in the [server environment](#environment-variables), and set `CALENDAR_ID` to your calendar's ID (Google Calendar settings > Integrate calendar). The account you authorize must have read access to that calendar.
7. Start or restart the app with `DEV_MODE` off. Open the dashboard using the same scheme, hostname, and port as the registered redirect URI, and approve Calendar access when redirected to Google.

Authorization uses the authorization-code flow with S256 PKCE. The server exchanges the code and stores and refreshes the tokens without sending them to the browser. If Google requires OAuth verification, verify ownership in Google Search Console for any domains listed under **Google Auth Platform > Branding > Authorized domains**.

If you deploy remotely, keep the dashboard private or require authentication at the reverse proxy and block direct access to the app. Google OAuth grants the server Calendar access; it does not restrict who can view the dashboard.

##### Migrating from External to Personal

Google does not let you switch an existing External project to Personal. Set up a separate Personal project and OAuth client as above, and register the same `GOOGLE_REDIRECT_URI` on the new client. Keep `CALENDAR_ID` unchanged if the Google Account that creates the Personal app can read that calendar. No rebuild is needed.

1. On the Pi, replace `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET` with the new client's values. Set `GOOGLE_TOKEN_FILE` to a new, unused path in the service user's private state directory, such as a file named `google-oauth-token-personal.json`. The old refresh token cannot be used with the new client.
2. Restart the app. If you edited the example systemd unit, run `sudo systemctl daemon-reload` before `sudo systemctl restart rust_app.service`. Open the dashboard and authorize with the account that created the Personal app. Confirm that Calendar events appear.
3. Keep the old client configuration and token file until the cutover works so you can restore them if needed. Once the old client is no longer used, revoke the old app's access in [Google Account connections](https://myaccount.google.com/connections) and remove the old token file.

#### Environment variables
Configuration is read at startup by `AppConfig::from_env` in `src/main.rs`. Export variables before `cargo run`, or use the systemd `Environment` entries below; restart the process after changes.

| Variable | Default / behavior |
| --- | --- |
| `GOOGLE_CLIENT_ID` | Unset; required for Google authorization. |
| `GOOGLE_CLIENT_SECRET` | Unset; required for Google authorization. Keep it on the server. |
| `GOOGLE_REDIRECT_URI` | `http://localhost:8080/oauth/callback`; must match the OAuth client's authorized redirect URI. HTTP is allowed only on `localhost`, `127.0.0.1`, or `[::1]`. |
| `CALENDAR_ID` | The hard-coded calendar ID in `src/main.rs`; set this to your own calendar ID. |
| `GOOGLE_TOKEN_FILE` | `data/google-oauth-token.json` when unset or blank. |
| `WEATHER_LATITUDE` | `58.14574000943632`; must be a finite number between -90 and 90. |
| `WEATHER_LONGITUDE` | `8.06137337891726`; must be a finite number between -180 and 180. Invalid coordinates prevent startup. |
| `SLIDESHOW_DIRECTORY` | `static/slideshow` when unset or blank; a missing directory produces an empty slideshow. |
| `SLIDESHOW_INTERVAL_SECONDS` | `30`; unset, invalid, or zero values fall back to 30 seconds. |
| `DEV_MODE` | Disabled unless the value is exactly `true`; uses the dashboard fixture instead of live weather and calendar requests. |

Relative paths are resolved from the process working directory. Slideshow images must be regular files directly inside the configured directory, with AVIF, GIF, JPEG/JPG, PNG, or WebP extensions.

### Build
Build the application
```bash script
cargo build --release --locked
```

> [!NOTE]
> Install the dependency audit tool once:
>```bash
>cargo install cargo-audit --locked
>```


Run audit check
```bash script
cargo audit
```

#### Running the application locally in dev mode

with cargo:
```bash script
DEV_MODE=true cargo run
```
or run the compiled binary
```bash script
DEV_MODE=true ./target/release/infoscreeen
```

Available at http://localhost:8080. In this mode, `/api/dashboard` reads `test-data/dashboard-response.json` and rebases its hourly weather dates to the current UTC date. Google credentials are not needed for the fixture dashboard; slideshow files and OAuth routes still use the normal configuration.

#### Tests
Run the same test command as `.github/workflows/build.yml`:

```bash
cargo test
```

### Run on startup Raspberry Pi 3
Build the release binary once on the Raspberry Pi, from the repository root, before starting the service:

```bash
cargo build --release --locked
```

The first release build can take a long time on a Raspberry Pi 3. Run the compiled binary directly in systemd so startup does not invoke Cargo or compile code.

```bash script
sudo nano /etc/systemd/system/rust_app.service
```
and paste this content:

```
[Unit]
Description=My Rust Cargo Application
After=network.target

[Service]
Type=simple
User=joakim
WorkingDirectory=/home/joakim/raspberry-pi-3-info-screen
Environment="GOOGLE_CLIENT_ID=your-client-id.apps.googleusercontent.com"
Environment="GOOGLE_CLIENT_SECRET=your-google-client-secret"
Environment="CALENDAR_ID=your-calendar-id"
Environment="WEATHER_LATITUDE=58.14574000943632"
Environment="WEATHER_LONGITUDE=8.06137337891726"
Environment="SLIDESHOW_DIRECTORY=/home/joakim/Bilder/info-screen"
Environment="SLIDESHOW_INTERVAL_SECONDS=30"
Environment="GOOGLE_TOKEN_FILE=/home/joakim/.local/state/info-screen/google-oauth-token.json"
ExecStart=/home/joakim/raspberry-pi-3-info-screen/target/release/infoscreeen
Restart=on-failure

[Install]
WantedBy=multi-user.target
```
Replace the username, paths, credentials, calendar ID, and weather coordinates with your own values. Keep the working directory set to the repository root so relative slideshow, token, and dev-mode fixture paths resolve correctly. The binary name is `infoscreeen`, as declared in `Cargo.toml`.

Then
```bash script
sudo systemctl daemon-reload
```
```bash script
sudo systemctl enable rust_app.service
```
```bash script
sudo systemctl start rust_app.service
```

After updating the application code, rebuild from the repository root and restart the service to use the new binary:

```bash
cargo build --release --locked && sudo systemctl restart rust_app.service
```

Verify the Service Status
```bash script
sudo systemctl status rust_app.service
```

check logs
```bash script
journalctl -u rust_app.service -f
```

# Launch in kiosk mode on the Raspberry Pi 3
``` bash
firefox \
--kiosk \
http://localhost:8080
```

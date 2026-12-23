# Privacy Policy

This policy describes how the Raspberry Pi 3 Info Screen app handles data. The app is self-hosted: the person who runs an installation decides how it is configured and who can access it.

## Google Calendar

### Google user data the app accesses

If you authorize Google Calendar, the app requests the read-only Calendar permission (`https://www.googleapis.com/auth/calendar.readonly`). That permission covers the calendars your Google account can access, but the app fetches events only from the calendar configured for the installation (`CALENDAR_ID`), for today and the next six days.

The app reads event titles and start and end dates or times, including all-day dates. Google's response may contain other fields, such as descriptions, locations, or attendees; the app does not use or display those fields. The app also receives a Google authorization code, an access token with its expiry information, and a refresh token if Google issues one. It does not receive your Google password or request access to Gmail, Drive, or your Google profile.

### How the app uses Google user data

The app groups event titles and dates or times by day for display on the dashboard. It exchanges the authorization code for tokens, uses the access token to read events, and uses the refresh token to renew access without repeatedly asking you to authorize the app. It does not create, edit, or delete events.

### Who receives Google user data

- **Google** receives the authorization code or refresh token when the app obtains or renews access. It receives the calendar ID and access token when the app requests events. See the [Google Privacy Policy](https://policies.google.com/privacy) for Google's handling of those requests.
- **Dashboard viewers** can see event titles and dates or times. Anyone who can see the display or reach the dashboard or its data endpoint can view those details without signing in.
- **OAuth API clients** receive tokens when they successfully exchange an authorization code or request a token refresh. Tokens are not included in the dashboard response.
- **The installation operator** and anyone with sufficient access to the host can access locally stored data. If the operator configures external hosting, proxy, logging, or backup services, those services may handle data on the operator's behalf.

The app does not send Google user data to the project maintainers, MET Norway, advertisers, or analytics services. It does not sell Google user data or use it for advertising.

### How the app protects sensitive Google user data

The app uses HTTPS to communicate with Google. Before exchanging an authorization code, it checks a single-use value tied to the browser that started authorization.

The app saves tokens and their expiry information on the installation's server in `GOOGLE_TOKEN_FILE` (default: `data/google-oauth-token.json`). On Unix, the app writes the token file with owner-only read and write permissions (`0600`). The app does not encrypt the file itself.

The dashboard uses HTTP by default and does not enforce sign-in. Operators should restrict access to the dashboard and its API endpoints, use an authenticated HTTPS proxy if exposing them remotely, and protect the token file and any backups with restricted access and encrypted storage.

### Retention and deletion of Google user data

- **Credentials** are kept in the token file across restarts until replaced or deleted. There is no fixed retention period.
- **Formatted calendar events** are cached in server memory, not in a persistent event store. The app treats the cache as fresh for two minutes, but this is not a deletion deadline. The last successful result stays in memory until a successful Calendar fetch replaces it or the app stops. It can still be displayed if an update fails.

You can decline Calendar access when prompted or revoke it later in [Google Account connections](https://myaccount.google.com/connections). Revoking access does not immediately clear local copies. To delete saved credentials and clear the server's event cache, the operator should stop the app, delete the configured token file and its `.tmp` companion if present, and restart without reauthorizing. Reload or close open dashboards to clear events still shown in those tabs. Any copies in operator-managed caches, backups, or logs must be deleted separately. These steps do not delete the original events from Google Calendar.

## Weather and slideshow

The server sends the configured latitude and longitude to MET Norway to retrieve forecasts. It does not request your device's location or send calendar events or slideshow photos to the weather provider.

Slideshow images and their filenames come from a directory on the server and are served to anyone who can reach the dashboard or slideshow endpoints. To stop serving a photo, the operator can remove it from the configured directory. Copies may remain in visitors' browser caches.

## Cookies and logs

When Google authorization starts, the app sets a cookie to match Google's response to the browser that started authorization. The cookie expires after 10 minutes. The app does not use cookies for analytics or advertising.

The app writes operational logs that can include configured file paths, request URLs, and errors returned by Google and other upstream services. The operator controls log access, retention, and deletion, as well as any additional hosting or proxy logging.

## Questions and updates

For privacy questions or deletion requests, contact the person who runs the installation. For general questions about the app, use the [public issue tracker](https://github.com/MikAoJk/raspberry-pi-3-info-screen/issues) without posting event details, photos, or credentials. Updates to this policy will be posted in this repository.

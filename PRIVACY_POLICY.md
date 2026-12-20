# Privacy Policy

This policy describes how the Raspberry Pi 3 Info Screen app handles data. The app is self-hosted: the person who runs an installation decides how it is configured and who can access it.

## Google Calendar

If you connect Google Calendar, the app requests read-only permission to the calendars your Google account can access. It fetches events from the calendar configured for the installation and displays their titles and start and end dates or times. The app does not collect your Google password, change calendar events, sell Google data, or use it for advertising. Google's handling of authorization and Calendar requests is covered by the [Google Privacy Policy](https://policies.google.com/privacy).

The server saves the access token and, when Google provides one, the refresh token to its configured token file (`GOOGLE_TOKEN_FILE`, which defaults to `data/google-oauth-token.json`). This lets the app keep fetching events after a restart. On Unix, the app creates the file with owner-only permissions. Tokens remain on disk until replaced or removed. The app caches formatted calendar events in server memory and can continue showing the last successful result when a calendar update fails.

The app does not require visitors to sign in. Anyone who can reach the dashboard or its data endpoints can view the displayed calendar events and slideshow photos. The operator should restrict access when displaying private content.

## Weather and slideshow

The server sends the configured latitude and longitude to MET Norway to retrieve forecasts. It does not request your device's location or send calendar events or slideshow photos to the weather provider. Slideshow images and their filenames come from a directory on the server and are served to dashboard visitors. Browsers may cache the images.

## Cookies and logs

When Google authorization starts, the app sets a cookie to match Google's response to the browser that started authorization. The cookie expires after 10 minutes. The app does not use cookies for analytics or advertising.

The app writes operational logs that can include configured file paths and errors from upstream services. The operator controls log retention and any additional hosting or proxy logging.

## Revoking access and deleting data

You can decline Calendar access or revoke it in [Google Account connections](https://myaccount.google.com/connections). Revoking access does not immediately remove local copies. To remove saved credentials and clear the server's calendar cache, the operator can stop the app, delete its token file, and restart the app. Reload open dashboards to clear events still shown in those tabs.

To stop serving a slideshow photo, the operator can remove it from the configured slideshow directory. Copies may remain in visitors' browser caches.

## Questions and updates

For privacy questions or deletion requests, contact the person who runs the installation. For general questions about the app, use the [public issue tracker](https://github.com/MikAoJk/raspberry-pi-3-info-screen/issues) without posting event details, photos, or credentials. Updates to this policy will be posted in this repository.

export type App = {
  /** The folder under `apps/` and under `src/content/docs/`, and the name of the logo. */
  id: string;
  /** Display name shown on the home page, in the app switcher, and in page titles. */
  name: string;
  /** Short role shown under the name in the app switcher. */
  blurb: string;
  /** Short summary shown on the home page and in `llms.txt`. */
  description: string;
};

/** Every app with documentation, in the order of the app switcher. The first one is the default. */
export const APPS = [
  {
    id: 'sous-files',
    name: 'Sous Files',
    blurb: 'File uploads & media',
    description: 'Direct-to-storage uploads, verification, media processing with ffmpeg, and signed webhooks.',
  },
  {
    id: 'sous-realtime',
    name: 'Sous Realtime',
    blurb: 'Real-time messaging',
    description:
      'Real-time messaging with channels, history, presence, and status over WebSocket, HTTP streaming, and SSE.',
  },
  {
    id: 'sous-push',
    name: 'Sous Push',
    blurb: 'Push notifications',
    description: 'Push notifications for iOS, macOS, Android and browsers, and the reason when one did not go out.',
  },
] as const satisfies App[];

export const DEFAULT_APP: App = APPS[0];

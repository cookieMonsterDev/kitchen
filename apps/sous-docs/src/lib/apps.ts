export type App = {
  /** The folder under `apps/` and under `src/content/docs/`, and the name of the logo. */
  id: string;
  /** Shown under the name in the app switcher. */
  blurb: string;
  description: string;
};

/** Every app with documentation, in the order of the app switcher. The first one is the default. */
export const APPS = [
  {
    id: 'sous-files',
    blurb: 'Bucket uploads',
    description:
      'A self-hosted server that replaces the cloud functions apps use to confirm bucket uploads. It issues presigned URLs, verifies the uploaded files, processes them with ffmpeg, and reports to your API through webhooks.',
  },
  {
    id: 'sous-realtime',
    blurb: 'Real-time messages',
    description:
      'A self-hosted server that keeps connections to the clients of your app and delivers messages to them in real time, with history, presence, activity and status. It runs as one process or as several nodes that share a Redis, and works with the official Centrifugo client SDKs.',
  },
] as const satisfies App[];

export const DEFAULT_APP: App = APPS[0];

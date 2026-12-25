/** The longest wait for one thing that a server or an SDK should do soon. */
export const PATIENCE_MS = 10_000;

/** Rejects with an explanation when the promise takes too long. */
export async function within(promise, what, milliseconds = PATIENCE_MS) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`waited ${milliseconds / 1000} s for ${what()}`)), milliseconds);
  });
  try {
    return await Promise.race([promise, timeout]);
  } finally {
    clearTimeout(timer);
  }
}

/** A Unix time that is at least so many seconds away, and less than one second more. */
export function secondsFromNow(seconds) {
  return Math.ceil(Date.now() / 1000) + seconds;
}

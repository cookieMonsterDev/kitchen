import { useEffect, useState } from 'react';
import { createRoot } from 'react-dom/client';
import { Check, Copy } from 'lucide-react';

const COPIED_MILLISECONDS = 1500;
const STATUS_MILLISECONDS = 4000;

/** Adds a copy button to every code sample, and makes `[data-copy-page]` copy the page as Markdown. */
export function CopyCode() {
  const [status, setStatus] = useState('');

  useEffect(() => {
    const timer = setTimeout(() => setStatus(''), STATUS_MILLISECONDS);
    return () => clearTimeout(timer);
  }, [status]);

  useEffect(() => {
    document.querySelectorAll<HTMLElement>('pre.astro-code').forEach((sample) => {
      if (sample.closest('.copy-block') != null) return;
      sample.setAttribute('translate', 'no');
      const block = document.createElement('div');
      block.className = 'copy-block';
      sample.replaceWith(block);
      const slot = document.createElement('div');
      slot.className = 'copy-slot';
      block.append(sample, slot);
      createRoot(slot).render(<CopyButton text={() => sample.innerText.trim()} onStatus={setStatus} />);
    });

    const pageButton = document.querySelector<HTMLButtonElement>('[data-copy-page]');
    pageButton?.addEventListener('click', () => {
      void copyPage(pageButton.dataset.copyPage ?? '').then(
        () => setStatus('Page copied'),
        () => setStatus('Copy failed. Open the Markdown to copy it yourself.'),
      );
    });
  }, []);

  return (
    <div role="status" className={status === '' ? 'sr-only' : 'copy-status'}>
      {status}
    </div>
  );
}

function CopyButton({ text, onStatus }: { text: () => string; onStatus: (status: string) => void }) {
  const [isCopied, setIsCopied] = useState(false);

  useEffect(() => {
    if (!isCopied) return;
    const timer = setTimeout(() => setIsCopied(false), COPIED_MILLISECONDS);
    return () => clearTimeout(timer);
  }, [isCopied]);

  async function copy() {
    try {
      await navigator.clipboard.writeText(text());
      setIsCopied(true);
      onStatus('Copied');
    } catch {
      onStatus('Copy failed');
    }
  }

  const Icon = isCopied ? Check : Copy;
  return (
    <button type="button" className="copy-button" aria-label="Copy code" onClick={() => void copy()}>
      <Icon className="size-4" aria-hidden="true" />
    </button>
  );
}

/** Safari allows this only if the clipboard is asked during the click, before the page has arrived. */
async function copyPage(url: string): Promise<void> {
  const page = fetch(url).then(async (response) => {
    if (!response.ok) throw new Error(`cannot load ${url}`);
    return new Blob([await response.text()], { type: 'text/plain' });
  });
  await navigator.clipboard.write([new ClipboardItem({ 'text/plain': page })]);
}

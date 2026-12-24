import { useEffect, useId, useMemo, useRef, useState, type ComponentProps } from 'react';
import { Search } from 'lucide-react';
import { searchDocs, type SearchDoc } from '@/lib/search';

type Props = { indexUrl: string; currentApp?: string | undefined };

async function loadIndex(url: string): Promise<SearchDoc[]> {
  const response = await fetch(url);
  if (!response.ok) throw new Error('search index unavailable');
  return response.json();
}

function statusText(hasFailed: boolean, index: SearchDoc[] | null, hitCount: number): string {
  if (hasFailed) return 'Search could not load. Check your connection and retry.';
  if (index == null) return 'Loading search…';
  return `${hitCount} ${hitCount === 1 ? 'result' : 'results'}`;
}

/** Looks like a search field. The menu for small screens has one of its own. */
export function SearchButton(props: ComponentProps<'button'>) {
  const [modifier, setModifier] = useState('Ctrl');
  useEffect(() => {
    if (/Mac|iPhone|iPad/.test(navigator.userAgent)) setModifier('⌘');
  }, []);

  return (
    <button
      type="button"
      aria-haspopup="dialog"
      aria-keyshortcuts="Control+K Meta+K"
      className="border-border bg-muted/60 text-muted-foreground hover:bg-muted hover:text-foreground flex h-11 w-full min-w-0 items-center gap-2.5 rounded-lg border px-3.5 text-sm transition-colors lg:w-72"
      {...props}
    >
      <Search className="size-5 shrink-0" aria-hidden="true" />
      <span className="min-w-0 flex-1 truncate text-left">Search documentation…</span>
      <kbd
        className="border-border bg-background hidden rounded-md border px-2 py-0.5 font-sans text-xs font-medium lg:inline"
        aria-hidden="true"
      >
        {modifier} K
      </kbd>
    </button>
  );
}

/** The search button of the header, and the dialog it opens. The index loads when it is first opened. */
export function DocsSearch({ indexUrl, currentApp }: Props) {
  const id = useId();
  const dialog = useRef<HTMLDialogElement>(null);
  const [index, setIndex] = useState<SearchDoc[] | null>(null);
  const [hasFailed, setHasFailed] = useState(false);
  const [query, setQuery] = useState('');
  const [active, setActive] = useState(0);
  const hits = useMemo(() => searchDocs(index ?? [], query, currentApp), [index, query, currentApp]);

  function open() {
    dialog.current?.showModal();
    if (index == null) load();
  }

  function load() {
    setHasFailed(false);
    loadIndex(indexUrl).then(setIndex, () => setHasFailed(true));
  }

  useEffect(() => {
    function openWithShortcut(event: KeyboardEvent) {
      if (event.key.toLowerCase() !== 'k' || !(event.metaKey || event.ctrlKey)) return;
      event.preventDefault();
      if (dialog.current?.open) dialog.current.close();
      else open();
    }
    document.addEventListener('keydown', openWithShortcut);
    return () => document.removeEventListener('keydown', openWithShortcut);
  });

  useEffect(() => {
    document.getElementById(`${id}-hit-${active}`)?.scrollIntoView({ block: 'nearest' });
  }, [active, id]);

  function moveOrOpen(event: React.KeyboardEvent) {
    const hit = hits[active];
    if (hit == null) return;
    if (event.key === 'Enter') {
      event.preventDefault();
      window.location.assign(hit.href);
    } else if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      const step = event.key === 'ArrowDown' ? 1 : hits.length - 1;
      setActive((active + step) % hits.length);
    }
  }

  return (
    <>
      <SearchButton onClick={open} />
      <dialog
        ref={dialog}
        className="docs-search-dialog"
        aria-labelledby={`${id}-title`}
        onClick={(event) => {
          // Only a click on the backdrop has the dialog itself as its target.
          if (event.target === event.currentTarget) dialog.current?.close();
        }}
      >
        <div className="border-border flex items-center justify-between border-b px-4 py-2">
          <h2 id={`${id}-title`} className="font-semibold">
            Search documentation
          </h2>
          <button type="button" className="min-h-11 rounded-md px-2" onClick={() => dialog.current?.close()}>
            Close search
          </button>
        </div>
        <div className="border-border border-b p-4">
          <input
            type="search"
            autoFocus
            value={query}
            placeholder="Field, variable, error code or provider"
            aria-label="Search terms"
            className="border-input bg-background min-h-11 w-full rounded-md border px-3 text-sm"
            onChange={(event) => {
              setQuery(event.target.value);
              setActive(0);
            }}
            onKeyDown={moveOrOpen}
            role="combobox"
            aria-autocomplete="list"
            aria-expanded={hits.length > 0}
            aria-controls={`${id}-hits`}
            aria-activedescendant={hits.length > 0 ? `${id}-hit-${active}` : undefined}
          />
        </div>
        <p role="status" className="text-muted-foreground px-4 py-2 text-sm">
          {statusText(hasFailed, index, hits.length)}
        </p>
        {hasFailed && (
          <button type="button" className="border-border m-4 min-h-11 rounded-md border px-3" onClick={load}>
            Retry search
          </button>
        )}
        <ul id={`${id}-hits`} role="listbox" aria-label="Search results" className="min-h-0 overflow-y-auto p-2">
          {hits.map((hit, position) => (
            <li key={hit.href} role="presentation">
              <a
                id={`${id}-hit-${position}`}
                href={hit.href}
                role="option"
                aria-selected={position === active}
                tabIndex={-1}
                onMouseEnter={() => setActive(position)}
                className="aria-selected:bg-accent block rounded-md p-3"
              >
                <span className="text-muted-foreground block text-xs">
                  {hit.app} · {hit.section}
                </span>
                <span className="block text-sm font-semibold">{hit.title}</span>
                <span className="text-muted-foreground block text-xs">{hit.detail}</span>
              </a>
            </li>
          ))}
        </ul>
      </dialog>
    </>
  );
}

import { useCallback, useEffect, useId, useMemo, useRef, useState, type ComponentProps } from 'react';
import { Search, X } from 'lucide-react';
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
      className="border-border bg-muted/60 text-muted-foreground hover:border-border-strong hover:bg-muted hover:text-foreground flex h-11 w-full min-w-0 cursor-pointer items-center gap-2.5 rounded-lg border px-3 text-sm transition-[color,background-color,border-color] duration-150 ease-out lg:h-9 lg:w-72 pointer-coarse:h-11"
      {...props}
    >
      <Search className="size-4 shrink-0" aria-hidden="true" />
      <span className="min-w-0 flex-1 truncate text-left">Search documentation…</span>
      <kbd
        className="border-border bg-background pointer-events-none hidden rounded border px-1.5 py-0.5 font-mono text-xs font-medium lg:inline"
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
  const input = useRef<HTMLInputElement>(null);
  const [isOpen, setIsOpen] = useState(false);
  const [index, setIndex] = useState<SearchDoc[] | null>(null);
  const [hasFailed, setHasFailed] = useState(false);
  const [query, setQuery] = useState('');
  const [active, setActive] = useState(0);
  const hits = useMemo(() => searchDocs(index ?? [], query, currentApp), [index, query, currentApp]);
  const hasLoaded = useRef(false);

  const load = useCallback(() => {
    hasLoaded.current = true;
    setHasFailed(false);
    loadIndex(indexUrl).then(setIndex, () => {
      hasLoaded.current = false;
      setHasFailed(true);
    });
  }, [indexUrl]);

  const open = useCallback(() => {
    if (!dialog.current?.open) {
      dialog.current?.showModal();
      setIsOpen(true);
      input.current?.focus();
    }
    if (!hasLoaded.current) load();
  }, [load]);

  useEffect(() => {
    function openWithShortcut(event: KeyboardEvent) {
      if (event.key.toLowerCase() !== 'k' || !(event.metaKey || event.ctrlKey)) return;
      event.preventDefault();
      if (dialog.current?.open) dialog.current.close();
      else open();
    }
    function closeRestoredDialog(event: PageTransitionEvent) {
      if (event.persisted && dialog.current?.open) dialog.current.close();
    }
    document.addEventListener('keydown', openWithShortcut);
    window.addEventListener('pageshow', closeRestoredDialog);
    return () => {
      document.removeEventListener('keydown', openWithShortcut);
      window.removeEventListener('pageshow', closeRestoredDialog);
    };
  }, [open]);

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
      <SearchButton aria-expanded={isOpen} aria-controls={`${id}-dialog`} onClick={open} />
      <dialog
        ref={dialog}
        id={`${id}-dialog`}
        className="docs-search-dialog"
        aria-labelledby={`${id}-title`}
        onClose={() => setIsOpen(false)}
        onClick={(event) => {
          // Only a click on the backdrop has the dialog itself as its target.
          if (event.target === event.currentTarget) dialog.current?.close();
        }}
      >
        <div className="border-border flex items-center justify-between border-b px-4 py-2.5">
          <h2 id={`${id}-title`} className="text-sm font-semibold">
            Search documentation
          </h2>
          <button
            type="button"
            aria-label="Close search"
            className="text-muted-foreground hover:bg-muted hover:text-foreground flex size-9 cursor-pointer items-center justify-center rounded-lg transition-[color,background-color,scale] duration-150 ease-out active:scale-97 pointer-coarse:size-11"
            onClick={() => dialog.current?.close()}
          >
            <X className="size-4" aria-hidden="true" />
          </button>
        </div>
        <div className="border-border border-b p-4">
          <input
            ref={input}
            type="search"
            autoFocus
            spellCheck={false}
            autoComplete="off"
            autoCorrect="off"
            autoCapitalize="off"
            value={query}
            placeholder="Search pages, endpoints, variables, or errors"
            aria-label="Search terms"
            className="border-border-strong bg-background placeholder:text-muted-foreground hover:border-input focus-visible:border-ring h-10 w-full rounded-lg border px-3 text-base transition-[color,border-color] duration-150 ease-out md:text-sm pointer-coarse:min-h-11"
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
        <p role="status" className="text-muted-foreground px-4 py-2 text-xs">
          {statusText(hasFailed, index, hits.length)}
        </p>
        {hasFailed && (
          <button
            type="button"
            className="border-border-strong bg-card hover:border-input hover:bg-accent m-4 inline-flex h-9 cursor-pointer items-center justify-center rounded-lg border px-3.5 text-sm font-medium transition-[background-color,border-color,scale] duration-150 ease-out active:scale-97 pointer-coarse:min-h-11"
            onClick={load}
          >
            Retry search
          </button>
        )}
        <ul
          id={`${id}-hits`}
          role="listbox"
          aria-label="Search results"
          className="min-h-0 overflow-y-auto overscroll-contain p-2"
        >
          {hits.map((hit, position) => (
            <li key={hit.href} role="presentation">
              <a
                id={`${id}-hit-${position}`}
                href={hit.href}
                role="option"
                aria-selected={position === active}
                tabIndex={-1}
                onMouseEnter={() => setActive(position)}
                className="aria-selected:bg-accent hover:bg-muted/60 block rounded-lg p-3 transition-colors"
              >
                <span className="text-muted-foreground block text-xs">
                  {hit.appName} · {hit.section}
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

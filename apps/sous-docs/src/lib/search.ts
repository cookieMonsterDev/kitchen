export type SearchHeading = {
  text: string;
  slug: string;
};

export type SearchDoc = {
  href: string;
  app: string;
  appName: string;
  title: string;
  description: string;
  section: string;
  headings: SearchHeading[];
  body: string;
};

export type SearchHit = {
  href: string;
  app: string;
  appName: string;
  title: string;
  detail: string;
  section: string;
};

type ScoredHit = { hit: SearchHit; score: number };

/**
 * Every word of the query must appear in a page. The pages of the current app come first. Titles
 * count most, then headings, then text.
 */
export function searchDocs(docs: SearchDoc[], query: string, currentApp?: string): SearchHit[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  return docs
    .map((doc) => scoreDoc(doc, words))
    .filter((scored) => scored != null)
    .sort((first, second) => rank(first.hit.app) - rank(second.hit.app) || second.score - first.score)
    .map((scored) => scored.hit);

  function rank(app: string): number {
    return app === currentApp ? 0 : 1;
  }
}

function scoreDoc(doc: SearchDoc, words: string[]): ScoredHit | null {
  const heading = bestHeading(doc.headings, words);
  let score = 0;
  for (const word of words) {
    const wordScore = scoreWord(doc, word);
    if (wordScore === 0) return null;
    score += wordScore;
  }
  return { hit: toHit(doc, heading), score };
}

function scoreWord(doc: SearchDoc, word: string): number {
  const title = doc.title.toLowerCase();
  if (title.startsWith(word)) return 80;
  if (title.includes(word)) return 60;
  if (doc.headings.some((heading) => heading.text.toLowerCase().includes(word))) return 40;
  if (doc.description.toLowerCase().includes(word)) return 20;
  if (doc.body.toLowerCase().includes(word)) return 5;
  return 0;
}

/** The heading with the most words of the query, so that a hit opens at the right place. */
function bestHeading(headings: SearchHeading[], words: string[]): SearchHeading | undefined {
  let best: SearchHeading | undefined;
  let bestCount = 0;
  for (const heading of headings) {
    const text = heading.text.toLowerCase();
    const count = words.filter((word) => text.includes(word)).length;
    if (count > bestCount) {
      best = heading;
      bestCount = count;
    }
  }
  return best;
}

function toHit(doc: SearchDoc, heading?: SearchHeading): SearchHit {
  return {
    href: heading == null ? doc.href : `${doc.href}#${heading.slug}`,
    app: doc.app,
    appName: doc.appName,
    title: doc.title,
    detail: heading?.text ?? doc.description,
    section: doc.section,
  };
}

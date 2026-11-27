/** Pixel-measured ellipsis shared by the floor's signs, name tags and tooltips. Paint never squeezes the glyphs. */
export function fitLabel(text: string, width: number, measure: (value: string) => number): string {
  if (!text || width <= 0) return '';
  if (measure(text) <= width) return text;
  const ellipsis = '…';
  if (measure(ellipsis) > width) return '';
  // Code points keep surrogate pairs intact, including for names with no spaces to break on.
  const letters = Array.from(text);
  let first = 0, last = letters.length;
  while (first < last) {
    const middle = Math.ceil((first + last) / 2);
    if (measure(letters.slice(0, middle).join('') + ellipsis) <= width) first = middle;
    else last = middle - 1;
  }
  let prefix = letters.slice(0, first).join('');
  const word = prefix.lastIndexOf(' ');
  if (word > 0 && letters[first] !== ' ') prefix = prefix.slice(0, word);
  return prefix.replace(/[\s:;,.·—–-]+$/u, '') + ellipsis;
}

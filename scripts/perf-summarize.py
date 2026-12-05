# Summarize raw/*.txt lines "TAG k=v ..." into median [min-max] (n) per group.
import re, sys, statistics as st, collections
def parse(path, tag):
    rows = []
    for line in open(path):
        i = line.find(tag + ' ')
        if i < 0: continue
        kv = dict(re.findall(r'(\w+)=([^\s]+)', line[i:]))
        rows.append(kv)
    return rows
def num(v):
    m = re.match(r'^(-?[\d.]+)', v)
    return float(m.group(1)) if m else None
def table(path, tag, key, fields):
    groups = collections.OrderedDict()
    for r in parse(path, tag):
        groups.setdefault(r.get(key), []).append(r)
    print(f'## {tag} from {path.split("/")[-1]} grouped by {key}')
    print('| ' + key + ' | n | ' + ' | '.join(fields) + ' |')
    print('|' + '---|' * (len(fields) + 2))
    for k, rs in groups.items():
        cells = []
        for f in fields:
            vals = [num(r[f]) if f in r else None for r in rs]
            vals = [v for v in vals if v is not None]
            if not vals: cells.append('-'); continue
            if len(vals) == 1: cells.append(f'{vals[0]:g}')
            else: cells.append(f'{st.median(vals):g} [{min(vals):g}-{max(vals):g}]')
        print(f'| {k} | {len(rs)} | ' + ' | '.join(cells) + ' |')
    print()
if __name__ == '__main__':
    path, tag, key = sys.argv[1:4]
    table(path, tag, key, sys.argv[4].split(','))

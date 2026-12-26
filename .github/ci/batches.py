# Runs every test in small groups, each in its own process; a group that ends early is repeated test by test.
import re,subprocess,sys,time
where,out=sys.argv[1],sys.argv[2]
def run(names,limit):
    pat='('+'|'.join(re.escape(n) for n in names)+')'
    try: r=subprocess.run(['swift','test','--skip-build','--no-parallel','--filter',pat],cwd=where,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,timeout=limit); return r.stdout.decode(errors='replace')
    except subprocess.TimeoutExpired as e: return (e.stdout or b'').decode(errors='replace')+'\nTIMED OUT'
names=sorted({re.sub(r'\(.*','',l.strip()).split('/')[-1].split('.')[-1] for l in subprocess.run(['swift','test','list','--skip-build'],cwd=where,capture_output=True,text=True).stdout.splitlines() if '(' in l})
names=[n for n in names if n and 'Benchmark' not in n]
print(len(names),'tests',flush=True); res={}; start=time.time()
def read(text):
    for m in re.finditer(r'([✔✘]) Test (\w+)\([^)]*\)(?: with \d+ test cases?)? (?:passed|failed)',text): res[m[2]]='ok' if m[1]=='✔' and res.get(m[2])!='FAILED' else 'FAILED'
    return 'Test run with' in text and 'TIMED OUT' not in text
want=set(open('.github/ci/again.txt').read().split()); names=[n for n in names if n in want]; print(len(names),'to repeat',flush=True)
def work(part):
    # A group that ends early loses its output, so it is halved until the test that ends it stands alone.
    part=[n for n in part if n not in res]
    if not part: return
    whole=read(run(part,60+6*len(part)))
    if whole: return
    left=[n for n in part if n not in res]
    if len(part)==1:
        if left: res[part[0]]='ENDED THE RUN'
        return
    if len(left)<len(part): return work(left)
    h=len(left)//2; work(left[:h]); work(left[h:])
for i in range(0,len(names),24):
    work(names[i:i+24])
    if (i//24)%5==4: print(i+24,'done',round(time.time()-start),'s',flush=True)
with open(out,'w') as f:
    for n in names: f.write(f'{n} {res.get(n,"not run")}\n')
c={}
for n in names: c[res.get(n,'not run')]=c.get(res.get(n,'not run'),0)+1
print(where,c,round(time.time()-start),'s',flush=True)
for n in names:
    if res.get(n)!='ok': print('NOTOK',n,res.get(n,'not run').replace(' ','_'),flush=True)

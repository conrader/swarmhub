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
    for m in re.finditer(r'([✔✘]) Test (\w+)\(.*?\) (?:passed|failed)',text): res[m[2]]='ok' if m[1]=='✔' and res.get(m[2])!='FAILED' else 'FAILED'
    return 'Test run with' in text and 'TIMED OUT' not in text
for i in range(0,len(names),40):
    part=names[i:i+40]
    if not read(run(part,300)):
        for n in part:
            if n not in res and not read(run([n],60)) and n not in res: res[n]='ENDED THE RUN'
with open(out,'w') as f:
    for n in names: f.write(f'{n} {res.get(n,"not run")}\n')
c={}
for n in names: c[res.get(n,'not run')]=c.get(res.get(n,'not run'),0)+1
print(where,c,round(time.time()-start),'s',flush=True)

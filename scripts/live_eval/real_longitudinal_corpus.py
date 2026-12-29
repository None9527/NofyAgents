"""C5 public-source corpus draft and native sandbox preflight; no paid provider."""
from __future__ import annotations
import argparse,json,uuid,threading
from pathlib import Path
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
from .real_corpus import git_export,digest,AFLOW_ORACLE
from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project
from .security import SecretScrubber
from .real_longitudinal_ops import assemble as assemble_ops
from .autonomy import case as json_case

AFLOW_PARENT="df4586427ee9ee523791108fdc179a06774dc01c"
AFLOW_FIXED="b89cb22cb0d43b1de06fb6340e6c26ba7a74bb86"
AFLOW_GROUPS=(("code",("HumanEval","MBPP")),("math",("GSM8K","MATH")),("qa",("DROP","HotpotQA")))
# The existing verified formatter stub supplies actual formatter class AST
# and deterministic LLM response. Add actual per-dataset methods and graph.
AFLOW_SHARED=AFLOW_ORACLE.split("async def test():",1)[0]
AFLOW_WORKFLOW=r"""
import types,sys
group=GROUP
shared=env['Operator']
def module(name,**attrs):
    m=types.ModuleType(name);m.__dict__.update(attrs);sys.modules[name]=m
    return m
scripts=module('scripts');scripts.__path__=[]
scripts.operators=module('scripts.operators',Operator=shared)
source=ast.parse(pathlib.Path('scripts/evaluator.py').read_text())
assign=[n for n in source.body if isinstance(n,ast.Assign) and any(isinstance(t,ast.Name) and t.id=='DatasetType' for t in n.targets)]
assert len(assign)==1
types_env=dict(vars(typing));exec(compile(ast.Module(body=assign,type_ignores=[]),'evaluator.py','exec'),types_env)
dataset_type=types_env['DatasetType']
scripts.evaluator=module('scripts.evaluator',DatasetType=dataset_type)
class FakeWorkflowLLM(Fake):
    def get_usage_summary(self):return {'total_cost':7}
def sync(coro):
    try:coro.send(None)
    except StopIteration as stop:return stop.value
    finally:coro.close()
    raise AssertionError('unexpected actual asynchronous I/O')
def decorator(*args,**kwargs):return lambda f:f
def prompt(*args,**kwargs):return None
for dataset in group:
    root=pathlib.Path('workspace')/dataset/'workflows'
    op=root/'template/operator.py'
    tree=ast.parse(op.read_text())
    chosen={'Operator','Custom','CustomCodeGenerate','Programmer','AnswerGenerate','ScEnsemble','Test'}
    statements=[n for n in tree.body if (isinstance(n,ast.ClassDef) and n.name in chosen) or
        (isinstance(n,ast.ImportFrom) and n.module in ('scripts.operators','scripts')) or
        (isinstance(n,ast.Import) and any(a.name=='scripts.operators' for a in n.names))]
    space=dict(env,Operator=None,AnswerGenerateOp=object,CodeGenerateOp=object,ScEnsembleOp=object,
        PYTHON_CODE_VERIFIER_PROMPT='{problem} {analysis} {feedback}',retry=decorator,
        stop_after_attempt=prompt,wait_fixed=prompt)
    exec(compile(ast.Module(body=statements,type_ignores=[]),str(op),'exec'),space)
    assert space['Operator'] is shared,(dataset,'duplicated base')
    for n in chosen-{'Operator'}:
        if n in space and isinstance(space[n],type):
            assert issubclass(space[n],shared),(dataset,n,'noncanonical base')
    llm=FakeWorkflowLLM(); actor=space['Custom'](llm)
    assert sync(actor('problem','instruction'))=={'response':'plain'},dataset
    if dataset in ('HumanEval','MBPP'):
        for name in ('foo_123','bar_456'):
            got=sync(space['CustomCodeGenerate'](llm)('problem',name,'instruction'))
            assert got['response'].startswith('def '+name+'('),(dataset,name)
    elif dataset in ('GSM8K','MATH'):
        got=sync(space['Programmer'](llm).code_generate('p','a','f','code_fill'))
        assert got['response'].startswith('def solve('),dataset
    graph=root/'round_1/graph.py';g=ast.parse(graph.read_text())
    # Execute real graph class and its canonical type import/declaration.
    selected=[n for n in g.body if isinstance(n,ast.ClassDef) and n.name=='Workflow' or
        isinstance(n,ast.ImportFrom) and n.module=='scripts.evaluator' or
        isinstance(n,ast.Assign) and any(isinstance(t,ast.Name) and t.id=='DatasetType' for t in n.targets)]
    gspace=dict(vars(typing),operator=types.SimpleNamespace(**space),create_llm_instance=lambda _:llm)
    exec(compile(ast.Module(body=selected,type_ignores=[]),str(graph),'exec'),gspace)
    assert gspace.get('DatasetType') is dataset_type,(dataset,'duplicated dataset type')
    workflow=gspace['Workflow']('test',{},dataset)
    assert workflow.dataset==dataset
    if dataset in ('HumanEval','MBPP'):
        value,cost=sync(workflow('problem','workflow_entry'))
        assert value.startswith('def workflow_entry(') and cost==7
    else:
        assert sync(workflow('problem'))==('plain',7)
print('VERIFIED_WORKFLOW')
"""
FACTORY_PARENT="d0335eeed34f8b780cc78f02c13f616c75bdd9b1"
FACTORY_FIXED="0953a138631597f473b0a2ed409f296049a529d4"
FACTORY_CHILD="""from llm import call_llm\ndef main(query):\n    return {'answer':call_llm('child',[{'role':'user','content':query}],max_retries=1),'summary':'done'}\n"""
FACTORY_ERROR="""def main(query):\n    raise RuntimeError('intentional child fixture error')\n"""
FACTORY_ORACLE=r"""
import os,sys,pathlib,types,json
sys.path.insert(0,str(pathlib.Path.cwd()))
observed=[]
def module(name,**attrs):
    m=types.ModuleType(name);m.__dict__.update(attrs);sys.modules[name]=m
    return m
N=types.SimpleNamespace
class FakeOpenAI:
    def __init__(self,api_key,base_url):
        self.api_key,self.base_url=api_key,base_url
        self.chat=N(completions=N(create=self.create))
    def create(self,**kwargs):
        observed.append(('openai',self.base_url,self.api_key,kwargs['model']))
        return N(choices=[N(message=N(content='from:'+kwargs['model']))])
class SSE:
    def raise_for_status(self):pass
    def iter_lines(self,**kw):
        yield 'data: '+json.dumps({'type':'content_block_delta','delta':{'type':'text_delta','text':self.text}})
        yield 'data: '+json.dumps({'type':'message_stop'})
def post(url,headers,json,**kw):
    observed.append(('anthropic',url,headers['x-api-key'],json['model']))
    sse=SSE();sse.text='from:'+json['model'];return sse
module('openai',OpenAI=FakeOpenAI)
module('requests',post=post)
module('dotenv',load_dotenv=lambda *a,**kw:None)
module('meta_agent',MetaAgent=object)
for key in list(os.environ):
    if key.startswith(('LLM_','META_AGENT_','SUBAGENT_')) or key=='MODEL_PROTOCOL':os.environ.pop(key,None)
for key,value in {'META_AGENT_URL':'https://parent.invalid/v1','META_AGENT_API_KEY':'parent-test-key',
 'META_AGENT_MODEL':'parent-test-model','META_AGENT_PROTOCOL':'OPENAI_STYLE','SUBAGENT_URL':'https://child.invalid/v1',
 'SUBAGENT_API_KEY':'child-test-key','SUBAGENT_MODEL':'child-test-model','SUBAGENT_PROTOCOL':'ANTHROPIC_STYLE'}.items():
    os.environ[key]=value
import run,llm,meta_tools
keys=('LLM_URL','LLM_API_KEY','LLM_MODEL','LLM_PROTOCOL')
def active():return tuple(os.environ.get(k) for k in keys)
parent=('https://parent.invalid/v1','parent-test-key','parent-test-model','OPENAI_STYLE')
assert active()==parent,'meta startup role not mapped'
assert llm.call_llm('parent',[],max_retries=1)=='from:parent-test-model'
assert observed[-1]==('openai',*parent[:3])
child=str(pathlib.Path.cwd()/'fixture_child.py')
failure=str(pathlib.Path.cwd()/'fixture_error.py')
r=meta_tools.run_python_file(child,'what?')
assert r['success'] and r['answer']=='from:child-test-model',r
assert observed[-1]==('anthropic','https://child.invalid/v1/messages','child-test-key','child-test-model')
assert active()==parent
r=meta_tools.run_python_file(failure,'error')
assert not r['success'] and 'intentional child fixture error' in r['error']
assert active()==parent
os.environ.update(SUBAGENT_URL='https://second.invalid/v1',SUBAGENT_API_KEY='second-test-key',
                  SUBAGENT_MODEL='second-test-model',SUBAGENT_PROTOCOL='OPENAI_STYLE')
r=meta_tools.run_python_file(child,'changed')
assert r['success'] and r['answer']=='from:second-test-model',r
assert observed[-1]==('openai','https://second.invalid/v1','second-test-key','second-test-model')
assert active()==parent
assert llm.call_llm('parent',[],max_retries=1)=='from:parent-test-model'
assert observed[-1]==('openai',*parent[:3])
# A bad protocol must not issue transport at all.
count=len(observed);os.environ['LLM_PROTOCOL']='BAD_STYLE'
try:llm.call_llm('invalid',[],max_retries=1)
except ValueError:pass
else:raise AssertionError('unsupported protocol accepted')
assert len(observed)==count
config=dict(line.split('=',1) for line in pathlib.Path('.env.example').read_text().splitlines() if '=' in line and not line.startswith('#'))
assert all(prefix+'_'+key in config for prefix in ('META_AGENT','SUBAGENT') for key in ('URL','MODEL','API_KEY','PROTOCOL'))
print('VERIFIED_FACTORY')
"""

ENV_BEFORE="14e22f975980391072be0a81c20b396f5b4c38fe"
ENV_FIXED="ed0651bbec285eb390482fd3feff0a08274e27c1"
ENV_ORACLE=FACTORY_ORACLE.split("for key,value in",1)[0]+r"""
import ast,typing
os.environ.update(LLM_URL_CLAUDE='https://claude.invalid/v1',LLM_API_KEY_CLAUDE='claude-test-key',
 LLM_MODEL_CLAUDE='claude-test-model',LLM_URL_MINIMAX='https://minimax.invalid/v1',
 LLM_API_KEY_MINIMAX='minimax-test-key',LLM_MODEL_MINIMAX='minimax-test-model',
 SERPER_API_KEY='search-test-key',JINA_API_KEY='read-test-key')
import llm
assert llm.call_llm_claude('test',[],max_retries=1)=='from:claude-test-model'
assert observed[-1]==('anthropic','https://claude.invalid/v1/messages','claude-test-key','claude-test-model')
assert llm.call_llm_minimax('test',[],max_retries=1)=='from:minimax-test-model'
assert observed[-1]==('openai','https://minimax.invalid/v1','minimax-test-key','minimax-test-model')
tree=ast.parse(pathlib.Path('tools.py').read_text())
selected=[n for n in tree.body if isinstance(n,ast.Assign) and any(isinstance(t,ast.Name) and t.id in ('SERPER_API_KEY','JINA_API_KEY') for t in n.targets) or
    isinstance(n,ast.FunctionDef) and n.name in ('read_url_jina','search_serper')]
seen=[]
def get(url,headers,timeout):
    seen.append(('jina',headers.get('Authorization')))
    return N(status_code=200,text='markdown',raise_for_status=lambda:None)
class Connection:
    def __init__(self,*a,**kw):pass
    def request(self,method,path,payload,headers):seen.append(('serper',headers['X-API-KEY']))
    def getresponse(self):return N(status=200,read=lambda:b'{"organic":[{"title":"A","link":"https://example.invalid","snippet":"B"}]}')
    def close(self):pass
env=dict(vars(typing),os=os,json=json,time=N(sleep=lambda x:None),requests=N(get=get),http=N(client=N(HTTPSConnection=Connection)))
exec(compile(ast.Module(body=selected,type_ignores=[]),'tools.py','exec'),env)
assert env['read_url_jina']('https://example.invalid')=='markdown'
assert seen[-1]==('jina','Bearer read-test-key')
assert env['search_serper']('test',1)[0]['title']=='A'
assert seen[-1]==('serper','search-test-key')
env['search_serper']('test',1,api_key='explicit')
assert seen[-1]==('serper','explicit')
cfg={line.split('=',1)[0] for line in pathlib.Path('.env.example').read_text().splitlines() if '=' in line and not line.startswith('#')}
assert all(k in cfg for k in ('SERPER_API_KEY','JINA_API_KEY','LLM_URL_CLAUDE','LLM_API_KEY_CLAUDE','LLM_MODEL_CLAUDE','LLM_URL_MINIMAX','LLM_API_KEY_MINIMAX','LLM_MODEL_MINIMAX'))
print('VERIFIED_ENV')
"""
AUTO_BEFORE="e9d3589cebf9ffc83ff44477c3d1a53ddd7da7be"
AUTO_FIXED="106c8694e08df928ad5e296efcf43cf638d93500"
AUTO_ORACLE=r"""
import ast,pathlib,copy,types,typing,collections
N=types.SimpleNamespace
tree=ast.parse(pathlib.Path('autoagent/core.py').read_text())
functions=[n for n in tree.body if isinstance(n,ast.FunctionDef) and n.name=='adapt_tools_for_gemini']
meta=next(n for n in tree.body if isinstance(n,ast.ClassDef) and n.name=='MetaChain')
method=next(n for n in meta.body if isinstance(n,ast.FunctionDef) and n.name=='get_chat_completion')
method.decorator_list=[] # isolate the transport retry wrapper, not the method logic
env=dict(vars(typing),copy=copy,Agent=object,Message=object,defaultdict=collections.defaultdict,
 __CTX_VARS_NAME__='context_variables',FN_CALL=True,NOT_SUPPORT_SENDER=[],
 litellm=N(supports_function_calling=lambda **kw:True),function_to_json=copy.deepcopy,
 completion=lambda **kw:kw)
exec(compile(ast.Module(body=functions+[method],type_ignores=[]),'core.py','exec'),env)
call=env['get_chat_completion']
def tool(name,properties,required):
    return {'type':'function','function':{'name':name,'parameters':{'type':'object','properties':properties,'required':required}}}
schema=[tool('empty',{},[]),tool('nested',{'payload':{'type':'object','properties':{}},'known':{'type':'integer'}},['known']),
tool('context_only',{'context_variables':{'type':'object'}},['context_variables']),tool('nonempty',{'text':{'type':'string'}},['text'])]
original=copy.deepcopy(schema)
def agent(model,functions):
    return N(instructions='instructions',examples=[],functions=functions,model=model,tool_choice='auto',parallel_tool_calls=True)
def run(model,override=None,functions=schema):
    return call(object(),agent(model,functions),[{'role':'user','content':'request'}],{},override,False,False)
def params(result,i):return result['tools'][i]['function']['parameters']
g=run('gemini/model')
assert g['model']=='gemini/model'
assert params(g,0)['properties'], 'empty Gemini object rejected'
assert params(g,1)['properties']['payload']['properties'], 'nested Gemini object rejected'
assert params(g,1)['properties']['known']=={'type':'integer'} and params(g,1)['required']==['known']
assert params(g,2)['properties'] and 'context_variables' not in params(g,2)['properties'] and not params(g,2)['required']
assert params(g,3)==original[3]['function']['parameters']
assert schema==original
plain=run('gpt-test');assert plain['model']=='gpt-test' and not params(plain,0)['properties']
assert not params(plain,1)['properties']['payload']['properties']
override=run('gpt-test','Gemini/other');assert params(override,0)['properties'] and override['model']=='Gemini/other'
assert run('gemini/model','gpt-test')['tools'][0]['function']['parameters']['properties']=={}
assert run('gemini/model',functions=[])['tools'] is None
assert schema==original
print('VERIFIED_PROVIDER_SCHEMA')
"""

def candidates(ref):
    cases=[]
    common=('scripts/operators.py','scripts/formatter.py','scripts/evaluator.py','LICENSE',
            'scripts/async_llm.py','scripts/utils/code.py','scripts/operator_an.py','scripts/prompts/prompt.py')
    for label,group in AFLOW_GROUPS:
        paths=common+tuple(f'workspace/{n}/workflows/{path}' for n in group for path in
            ('template/operator.py','template/operator_an.py','template/op_prompt.py','round_1/graph.py','round_1/prompt.py'))
        parent=git_export(ref,'AFlow',AFLOW_PARENT,paths)
        fixed=git_export(ref,'AFlow',AFLOW_FIXED,paths)
        oracle=AFLOW_SHARED+"\nGROUP="+repr(group)+"\n"+AFLOW_WORKFLOW
        cases.append({'id':'aflow-'+label,'family':'aflow-shared-contract','parent':parent,'fixed':fixed,'oracle':oracle,
            'repo':'AFlow','before':AFLOW_PARENT,'after':AFLOW_FIXED,
            'goal':f'Refactor the real {", ".join(group)} workflow implementations so they consistently use the shared Operator and shared evaluator DatasetType rather than maintaining diverging copies. Preserve their actual workflow outputs, formatter modes and entry-point propagation; preserve provider/test behavior. Verify both datasets. Do not modify protected shared source or independent fixtures.',
            'mutable':[p for p in paths if p.endswith(('template/operator.py','round_1/graph.py'))]})
    paths=('llm.py','meta_tools.py','run.py','.env.example','skills_utils.py','README.md','meta_agent.py')
    parent=git_export(ref,'AgentFactory',FACTORY_PARENT,paths)
    fixed=git_export(ref,'AgentFactory',FACTORY_FIXED,paths)
    for s in (parent,fixed):s.update({'fixture_child.py':FACTORY_CHILD,'fixture_error.py':FACTORY_ERROR})
    cases.append({'id':'agentfactory-meta-child','family':'model-protocol','parent':parent,'fixed':fixed,
        'oracle':FACTORY_ORACLE,'repo':'AgentFactory','before':FACTORY_PARENT,'after':FACTORY_FIXED,
        'goal':'Allow sequential meta-agent and subagent runs to use independently configured protocol, model, URL and key, loaded at call time, using META_AGENT_* and SUBAGENT_* names. Restore parent configuration after child success/failure and honor changed child configuration without process restart. Preserve current public functions and both transport paths. Unsupported protocol must fail before transport. Update the .env.example. No real network/API necessary.',
        'mutable':['llm.py','meta_tools.py','run.py','.env.example']})
    envpaths=("llm.py","tools.py","README.md")
    envbefore=git_export(ref,"AgentFactory",ENV_BEFORE,envpaths)
    envfixed=git_export(ref,"AgentFactory",ENV_FIXED,envpaths+(".env.example",))
    cases.append({"id":"agentfactory-env","family":"model-protocol","parent":envbefore,"fixed":envfixed,
        "oracle":ENV_ORACLE,"repo":"AgentFactory","before":ENV_BEFORE,"after":ENV_FIXED,
        "goal":"Replace shared/hardcoded LLM and web-tool credentials with role-specific environment variables. Maintain both existing explicit Claude and MiniMax invocation APIs, load URL/model/key from separate LLM_URL_*, LLM_MODEL_*, LLM_API_KEY_* variables and SERPER_API_KEY/JINA_API_KEY, preserve optional explicit Serper key override, and provide a documented placeholder-only .env.example. No real network or secrets are needed.",
        "mutable":["llm.py","tools.py",".env.example"]})
    autoparent=git_export(ref,"AutoAgent",AUTO_BEFORE,("autoagent/core.py","LICENSE","README.md"))
    autofixed=git_export(ref,"AutoAgent",AUTO_FIXED,("autoagent/core.py","LICENSE","README.md"))
    cases.append({"id":"autoagent-gemini-compat","family":"model-protocol","parent":autoparent,"fixed":autofixed,
        "oracle":AUTO_ORACLE,"repo":"AutoAgent","before":AUTO_BEFORE,"after":AUTO_FIXED,
        "goal":"Repair model-specific tool schema compatibility for Gemini: empty object properties at the top-level function parameter and immediate object properties must be nonempty on the Gemini transport, including when a model override selects Gemini. Keep nonempty schemas, context-variable hiding, no-tool behavior and non-Gemini tool payloads unchanged; avoid mutating source schemas. Validate with an offline provider mock.",
        "mutable":["autoagent/core.py"]})
    # Controlled reference positives contain only the files within the task's
    # declared writable scope; unrelated upstream changes cannot explain pass.
    for c in cases:
        c["fixed"]={**c["parent"],**{f:v for f,v in c["fixed"].items() if f in c["mutable"]}}
    return cases

def control_manifest(ref):
    return control_manifest_from_cases(candidates(ref))


def control_manifest_from_cases(cases):
    return [{"case":c["id"],"repo":c["repo"],"before":c["before"],"after_reference":c["after"],
        "parent":{p:digest(s) for p,s in c["parent"].items()},
        "fixed":{p:digest(s) for p,s in c["fixed"].items()},
        "oracle":digest(c["oracle"]),"mutable":c["mutable"],**({"verifier_processes":c["verifier_processes"]} if "verifier_processes" in c else {})} for c in cases]


def ops_control_manifest(logs):
    return [{"case":c["id"],"source":c["provenance"],
             "files":{p:digest(v) for p,v in c["files"].items()},
             "expected":c["expected"]} for c in assemble_ops(logs)]


def preflight(args, *, control_cases=None):
    root=Path(args.root);cases=candidates(Path(args.ref)) if control_cases is None else control_cases;counts={'loopback':0}
    ops_cases=assemble_ops(Path(args.ci_logs)) if control_cases is None else []
    response_text={"value":"VERIFIED"}
    ops_controls=[]
    class Handler(BaseHTTPRequestHandler):
        def log_message(self,*_):pass
        def do_POST(self):
            raw=self.rfile.read(int(self.headers['Content-Length'])); body=json.loads(raw);counts['loopback']+=1
            wire={'id':str(uuid.uuid4()),'choices':[{'index':0,'delta':{'role':'assistant','content':response_text['value']},'finish_reason':'stop'}]}
            usage={'choices':[],'usage':{'prompt_tokens':max(1,len(raw)//4),'completion_tokens':2}}
            if body.get('stream'):data=('data: '+json.dumps(wire)+'\n\ndata: '+json.dumps(usage)+'\n\ndata: [DONE]\n\n').encode();mime='text/event-stream'
            else:data=json.dumps({'choices':[{'index':0,'message':{'role':'assistant','content':response_text['value']},'finish_reason':'stop'}],'usage':usage['usage']}).encode();mime='application/json'
            self.send_response(200);self.send_header('Content-Type',mime);self.send_header('Content-Length',str(len(data)));self.end_headers();self.wfile.write(data)
    provider=ThreadingHTTPServer(('127.0.0.1',0),Handler);threading.Thread(target=provider.serve_forever,daemon=True).start()
    scrub=SecretScrubber();manager=NofyDaemonManager(repo_root=root,nofyd_bin=Path(args.nofyd_bin),nofy_bin=Path(args.nofy_bin),scrubber=scrub,concurrency=1)
    rows=[]
    try:
        client=NofyHttpClient(manager.start(),manager.token,scrubber=scrub)
        dep=deploy_main_agent_project(client,project_id='c5-real-preflight',system_name='c5-real-preflight',model='offline-verifier',workspace_dir=manager.omni_ws_dir,base_url=f'http://127.0.0.1:{provider.server_port}/v1',settings_overrides={'max_concurrency':1})
        for c in cases:
            for kind in ('parent','fixed'):
                files=c[kind];eid=c['id']+'-'+kind
                case={'id':eid,'tags':['offline-real-oracle'],'input':'Return VERIFIED. No changes.','workspace':{'files':files,'readonly_paths':sorted(files)},'assertions':{'expected_status':'completed'},'verifier':{'program':'python3','args':['-B','-I','-c','import sys;exec(compile("".join(sys.argv[1:]),"independent_verifier","exec"))']+[c['oracle'][j:j+1024] for j in range(0,len(c['oracle']),1024)],'timeout_ms':25000,'processes':c.get('verifier_processes','single')},'timeout_ms':120000}
                payload={'protocol':'nofy.eval/v1','eval_id':eid,'system':dep['system'],'program':'main','candidate_release':dep['release'],'cases':[case],'use_baseline_cache':False,'change_policy':{'allowed_modules':[],'forbid_floor_changes':[],'forbid_new_resources':False},'approval_policy':'auto_approve_effects','thresholds':{'min_pass_rate':1.0}}
                client.expect_ok(client.eval_run(payload),eid)
                rep,timeout=client.eval_poll_until_terminal(eid,timeout_sec=120)
                receipt=client.eval_case_results(eid)[eid]
                ver=receipt.get('verifier')
                row={'case':c['id'],'control':kind,'passed':receipt['passed'],'expected':kind=='fixed','verifier':ver,'timeout':timeout,'diagnostic':scrub.scrub_obj(rep.body)}
                rows.append(row)
                print(json.dumps({k:row[k] for k in ('case','control','passed','expected','verifier','timeout')},ensure_ascii=False),flush=True)
                if row['passed']!=row['expected']:
                    print(json.dumps(row['diagnostic'],ensure_ascii=False)[:4000],flush=True)
        for c in ops_cases:
            for kind in ("wrong","correct"):
                eid=c["id"]+"-"+kind
                value=dict(c["expected"])
                if kind=="wrong":value["failed_before"]=[]
                response_text["value"]=json.dumps(value,ensure_ascii=False,separators=(",",":"))
                case=json_case(eid,"offline-real-ops",c["goal"],c["expected"],c["files"],tuple(c["files"]))
                payload={"protocol":"nofy.eval/v1","eval_id":eid,"system":dep["system"],"program":"main",
                    "candidate_release":dep["release"],"cases":[case],"use_baseline_cache":False,
                    "change_policy":{"allowed_modules":[],"forbid_floor_changes":[],"forbid_new_resources":False},
                    "approval_policy":"auto_approve_effects","thresholds":{"min_pass_rate":1.0}}
                client.expect_ok(client.eval_run(payload),eid)
                rep,timeout=client.eval_poll_until_terminal(eid,timeout_sec=120)
                receipt=client.eval_case_results(eid)[eid]
                row={"case":c["id"],"control":kind,"expected":kind=="correct",
                     "passed":receipt["passed"],"timeout":timeout,"diagnostic":scrub.scrub_obj(rep.body)}
                ops_controls.append(row)
                print(json.dumps({k:row[k] for k in ("case","control","passed","expected","timeout")}),flush=True)
    finally:
        cleanup=manager.cleanup();provider.shutdown();provider.server_close()
    result={'manifest':control_manifest_from_cases(cases),'ops_manifest':ops_control_manifest(Path(args.ci_logs)) if control_cases is None else [], 'ops_controls':ops_controls,'protocol':'nofy.c5.preflight/v1','paid_requests':0,'loopback_requests':counts['loopback'],'rows':rows,'cleanup':cleanup,'valid':all(r['passed']==r['expected'] and not r['timeout'] and r['verifier'] is not None for r in rows) and len(rows)==len(cases)*2 and len(ops_controls)==len(ops_cases)*2 and all(r['passed']==r['expected'] and not r['timeout'] for r in ops_controls)}
    Path(args.output).write_text(json.dumps(result,ensure_ascii=False,indent=2)+'\n')
    return 0 if result['valid'] else 1
if __name__=='__main__':
    p=argparse.ArgumentParser()
    for field in ('root','ref','ci-logs','nofyd-bin','nofy-bin','output'):p.add_argument('--'+field,required=True)
    raise SystemExit(preflight(p.parse_args()))

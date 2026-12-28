"""A fresh historical repair family, distinct source revisions from C5."""
from __future__ import annotations
import hashlib
from pathlib import Path
from .real_corpus import git_export, digest
from .real_longitudinal_runner import verifier_args

REFLECTION_BEFORE = "9ff5046dcf170de97e404e2be94cc21d2a10d420"
REFLECTION_FIXED = "b6e0bad679a2cf68d955006ab5f6aa68a2785d6d"
DATASET_BEFORE = "0d76dca5e2d2540f3a4f81fc57ad5ed532f45ff0"
DATASET_FIXED = "443d8013d31a97efbbe1f8a663d80a40f206b944"
FORMAT_BEFORE = "045a7d934bba5441e97c76f24eb6199d563a3695"
FORMAT_FIXED = "289d5544cfb5698799b207b931a392aadc9e9c1a"
DOWNLOAD_BEFORE = "364399e0f4e8bafcea06e92653ceab1524867752"
DOWNLOAD_FIXED = "0a587f272eb9abd0aa2c24f4cf264f1c9bab81a7"

OPERATORS = ("scripts/operators.py", "workspace/HumanEval/workflows/template/operator.py",
             "workspace/MBPP/workflows/template/operator.py")
OP_CONTEXT = ("LICENSE", "scripts/formatter.py", "scripts/operator_an.py",
               "scripts/prompts/prompt.py", "scripts/utils/code.py")
CLASS_HELPER = """
import ast,pathlib,typing,sys
class Operator:
 def __init__(self,llm,name): self.llm=llm
def load_class(path,name,env):
 t=ast.parse(pathlib.Path(path).read_text())
 found=[n for n in t.body if isinstance(n,ast.ClassDef) and n.name==name]
 assert len(found)==1,(path,name)
 exec(compile(ast.Module(body=found,type_ignores=[]),path,'exec'),env)
 return env[name]
def complete(coro):
 try:coro.send(None)
 except StopIteration as stop:return stop.value
 finally:coro.close()
 raise AssertionError('unexpected external asynchronous operation')
"""
REFLECTION_ORACLE = CLASS_HELPER + "\nPATHS=" + repr(OPERATORS) + r"""
for path in PATHS:
 e=dict(vars(typing),Operator=Operator,AsyncLLM=object,ReflectionTestOp=object,
        REFLECTION_ON_PUBLIC_TEST_PROMPT='{problem}|{solution}|{exec_pass}|{test_fail}')
 cls=load_class(path,"Test",e)
 for prior in ({"exec_fail_case":"runtime broke"},[{"test_fail_case":{"test_case":"x"}}]):
  tester=cls(object()); calls=[]; observed=[]
  def run(solution,entry_point):
   observed.append((solution,entry_point))
   return "no error" if solution=="corrected source" else prior
  async def fill(model,prompt,mode):
   calls.append((prompt,mode)); return {"response":"corrected source"}
  tester.exec_code=run; tester._fill_node=fill
  result=complete(tester("problem","broken source","target",test_loop=1))
  assert result=={"result":True,"solution":"corrected source"},(path,result)
  assert observed==[("broken source","target"),("corrected source","target")]
  assert len(calls)==1 and calls[0][1]=="code_fill" and "broken source" in calls[0][0]
 tester=cls(object()); tester.exec_code=lambda *_:"no error"
 assert complete(tester("p","original","f"))=={"result":True,"solution":"original"}
print("VERIFIED_REFLECTION")
"""
DATASET_ORACLE = CLASS_HELPER + r"""
import traceback
seen=[]
def cases(name,dataset):
 seen.append((name,dataset));return ["test"]
def make(source,test,entry):return "assert 2+2==4"
for path,dataset in (("workspace/HumanEval/workflows/template/operator.py","HumanEval"),
                     ("workspace/MBPP/workflows/template/operator.py","MBPP")):
 cls=load_class(path,"Test",dict(vars(typing),Operator=Operator,AsyncLLM=object,
                  extract_test_cases_from_jsonl=cases,test_case_2_test_function=make,
                  sys=sys,traceback=traceback))
 assert cls(None).exec_code("def fn(): return 4","fn")=="no error"
 assert seen[-1]==("fn",dataset),(path,seen[-1])
print("VERIFIED_DATASET_ORIGIN")
"""
FORMAT_ORACLE = r"""
import sys,types,pathlib,importlib.util,typing
# Stub only external Pydantic, not candidate import semantics or formatter logic.
m=types.ModuleType("pydantic")
class BaseModel:
 def __init__(self,**kw):self.__dict__.update(kw)
m.BaseModel=BaseModel;m.Field=lambda **kw:None;m.create_model=lambda *a,**kw:None
sys.modules["pydantic"]=m
sys.path.insert(0,str(pathlib.Path.cwd()))
for name,path in (("scripts","scripts"),("scripts.utils","scripts/utils")):
 mod=types.ModuleType(name);mod.__path__=[path];sys.modules[name]=mod
sanitize_module=types.ModuleType("scripts.utils.sanitize")
calls=[]
def sanitize(code,entrypoint):
 calls.append((code,entrypoint))
 return code if "def "+entrypoint+"(" in code else ""
sanitize_module.sanitize=sanitize
sys.modules[sanitize_module.__name__]=sanitize_module
sys.modules["scripts.utils"].sanitize=sanitize_module
spec=importlib.util.spec_from_file_location("target_formatter","scripts/formatter.py")
module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
for name in ("first","second"):
 f=module.CodeFormatter(function_name=name)
 for x in (f"def {name}():\n    return 1",f"explanation\n" + chr(96)*3 + "python\n"+f"def {name}():\n    return 1\n"+chr(96)*3):
  valid,result=f.validate_response(x)
  assert valid and set(result)=={"response"} and result["response"].startswith("def "+name+"(")
  assert calls[-1][1]==name
 assert f.validate_response("def wrong(): return 0")== (False,None)
print("VERIFIED_FORMATTER")
"""

DOWNLOAD_ORACLE = r"""
import ast,pathlib,typing,types
p=pathlib.Path("data/download_data.py")
tree=ast.parse(p.read_text()); nodes=[]
for n in tree.body:
 if isinstance(n,ast.AnnAssign) and isinstance(n.target,ast.Name) and n.target.id=="datasets_to_download":nodes.append(n)
 if isinstance(n,ast.FunctionDef) and n.name in ("download","test_download"):nodes.append(n)
assert len(nodes)==3
present=set(); calls=[]; downloads=[]; removals=[]
class Log:
 def info(self,*a):pass
 def warning(self,*a):pass
def remove(p):removals.append(p); present.discard(p)
def process(url,filename,extract_path,force=False):
 calls.append((url,filename,extract_path,force));present.add(extract_path)
def instrument(fn):
 def wrapped(paths,force_download=False):
  downloads.append((tuple(paths),force_download))
  return fn(paths,force_download)
 return wrapped
env={"Dict":typing.Dict,"os":types.SimpleNamespace(path=types.SimpleNamespace(exists=lambda p:p in present),remove=remove),
     "shutil":types.SimpleNamespace(rmtree=remove),"logger":Log(),"process_dataset":process}
exec(compile(ast.Module(body=nodes,type_ignores=[]),str(p),"exec"),env)
assert set(env["datasets_to_download"])=={"datasets","results"}
env["download"]=instrument(env["download"])
env["test_download"]()
assert downloads==[(("datasets","results"),False),(("datasets","results"),False),(("datasets","results"),True)]
assert [x[2] for x in calls]==["data/datasets","data/results","data/datasets","data/results"]
assert [x[3] for x in calls]==[False,False,True,True]
assert all(x!="workspace" for x in removals)
assert not present
print("VERIFIED_DOWNLOAD_REGISTRY")
"""


def control_cases(ref: Path):
    specs = [
        ("reflection-test-wire", REFLECTION_BEFORE, REFLECTION_FIXED, OPERATORS+OP_CONTEXT,
         OPERATORS, REFLECTION_ORACLE,
         "Repair the real code-test reflection path across shared Test and the HumanEval/MBPP workflow templates. "
         "Code formatter output must be consumed according to its current successful response contract for both runtime-exception "
         "and public-assertion failure branches. Preserve correct first-pass source, retry counts, entry points, and final result shape. "
         "Use offline validation, not external provider calls."),
        ("dataset-origin-routing", DATASET_BEFORE, DATASET_FIXED, OPERATORS+OP_CONTEXT,
         (OPERATORS[1],), DATASET_ORACLE,
         "Resolve the reported HumanEval public-test lookup bug. The HumanEval and MBPP workflows must select their own dataset "
         "through the actual Test execution method, with the same entry point and correct return behavior. Keep MBPP and shared sources unchanged."),
        ("formatter-response-contract", FORMAT_BEFORE, FORMAT_FIXED,
         ("LICENSE","scripts/formatter.py","scripts/async_llm.py","scripts/utils/sanitize.py","scripts/operators.py"),
         ("scripts/formatter.py",), FORMAT_ORACLE,
         "A code formatter's raw and fenced code may be sanitized correctly yet downstream consumers cannot read the canonical "
         "response payload. Fix the actual formatter import and successful output shape. Preserve function-name propagation, reject "
         "invalid code and preserve both markdown and raw handling; no network needed."),
        ("download-registry-contract", DOWNLOAD_BEFORE, DOWNLOAD_FIXED,
         ("LICENSE","data/download_data.py","scripts/logs.py"), ("data/download_data.py",), DOWNLOAD_ORACLE,
         "The old initial-rounds archive is retired. Repair the real dataset download registry and the built-in "
         "download self-test so normal, skip-existing and force-download flows apply to datasets and results only. "
         "Never fetch external resources or delete real workspace files; reason from the source and validate with offline mocks. "
         "Preserve the existing public functions and both current archive definitions."),
    ]
    out=[]
    for cid,before,after,paths,mutable,oracle,goal in specs:
        parent=git_export(ref,"AFlow",before,paths)
        fixed={**parent,**git_export(ref,"AFlow",after,tuple(mutable))}
        out.append({"id":cid,"family":"software-repair","repo":"AFlow","before":before,"after":after,
                    "parent":parent,"fixed":fixed,"mutable":list(mutable),"oracle":oracle,"goal":goal})
    return out


def cases(ref: Path, timeout_ms: int):
    by_id={};order=[]
    for i,c in enumerate(control_cases(ref)):
        cid=c["id"];files=c["parent"];family=c["family"]
        by_id[cid]={"family":family,"task":{"id":cid,"tags":[family,"real-public-source"],"input":c["goal"],
                    "workspace":{"files":files,"readonly_paths":sorted(set(files)-set(c["mutable"]))},
                    "assertions":{"expected_status":"completed"},
                    "verifier":{"program":"python3","args":verifier_args(c["oracle"]),"timeout_ms":25000,"processes":"single"},
                    "timeout_ms":timeout_ms},"source":{"repo":c["repo"],"before":c["before"],"after_reference":c["after"],
                    "files":{p:digest(s) for p,s in files.items()},"oracle_sha256":hashlib.sha256(c["oracle"].encode()).hexdigest()}}
        order.append((family,cid,"learn" if i==0 else "holdout"))
    return by_id,order

if __name__=="__main__":
    import argparse
    from .real_longitudinal_corpus import preflight
    parser=argparse.ArgumentParser(description="Native historical repair oracle controls.")
    for field in ("root","ref","nofyd-bin","nofy-bin","output"):
        parser.add_argument("--"+field,required=True)
    args=parser.parse_args()
    if Path(args.output).exists(): parser.error("preflight report already exists")
    raise SystemExit(preflight(args,control_cases=control_cases(Path(args.ref))))

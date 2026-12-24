"""Exact source projection for the official Main resource advice ablation."""
from __future__ import annotations

import copy
import json


def ref_key(ref):
    return ref["id"], ref["version"]


def resource_off_document(document, system_name):
    clone=copy.deepcopy(document)
    matches=[m for m in clone["modules"] if m["factory"]=="context.resource_status"]
    if len(matches)!=1:
        raise ValueError("expected exactly one official resource advisory")
    subject=ref_key(matches[0]["reference"])
    definition=clone["programs"]["main"]["definition"]
    linked=definition["context_sources"]
    retained=[r for r in linked if ref_key(r)!=subject]
    if len(linked)-len(retained)!=1:
        raise ValueError("expected exactly one advisory context link")
    definition["context_sources"]=retained
    # The module has no other required consumers. The locked compiler will
    # independently reject any dangling reference after this exact projection.
    clone["modules"]=[m for m in clone["modules"] if ref_key(m["reference"])!=subject]
    clone["name"]=system_name
    return clone


def deploy_without_resource_status(client, original_project, target_project, system_name):
    checked=client.release_check({"project_id":original_project})
    client.expect_ok(checked,"resolve official Main advisory variant")
    doc=json.loads(checked.raw)["bundle"]["document"]
    off=resource_off_document(doc,system_name)
    def file(value):
        return {"encoding":"utf8","content":json.dumps(value,ensure_ascii=False),"executable":False}
    source={"declaration":"preset.json","files":{
        "preset.json":file({"format":"nofy.preset/v1","system":off}),
        "project.json":file({"format":"nofy.project/v1","declaration":"preset.json","settings":"settings.json"}),
        "settings.json":file({})}}
    client.expect_ok(client.project_create(target_project,source=source,extra={"agent":"main"}),
                     "create exact advisory ablation")
    checked=client.expect_ok(client.release_check({"project_id":target_project}),"check advisory ablation")
    published=client.expect_ok(client.release_deploy({"project_id":target_project},mode="publish"),
                               "publish advisory ablation")
    release=published.get("release") or (published.get("publication") or {}).get("release")
    if not release or release!=checked.get("release"):
        raise RuntimeError("advisory off release differs from checked digest")
    return {"project_id":target_project,"system":system_name,"release":release}

import test from "node:test";
import assert from "node:assert/strict";
import { ApiClient } from "../src/lib/api.ts";
import { initialFinishChoice, publicationChange } from "../src/lib/projects.ts";

test("new projects default to one branch and one pull request per plan", () => {
  assert.equal(initialFinishChoice(),"idea_branch");
  assert.deepEqual(publicationChange(undefined,initialFinishChoice()),{publication:{mode:"idea_branch"}});
  assert.deepEqual(publicationChange(undefined,"auto_merge"),{publication:{mode:"auto_merge"}});
  assert.deepEqual(publicationChange(undefined,"verify"),{publication:{mode:"verify"}});
});
test("unrelated edits preserve authoritative current and legacy project policy", () => {
  for(const mode of ["verify","auto_merge","manual_merge"]) {
    const project={publication:{mode,status:"ready"}};
    assert.equal(initialFinishChoice(project),mode);
    assert.deepEqual(publicationChange(project,initialFinishChoice(project)),{});
  }
  assert.equal(initialFinishChoice({completion_action:"merge"}),"preserve");
  assert.deepEqual(publicationChange({completion_action:"merge"},"preserve"),{});
  assert.deepEqual(publicationChange({publication:{mode:"manual_merge"}},"auto_merge"),{publication:{mode:"auto_merge"}});
  assert.deepEqual(publicationChange({publication:{mode:"auto_merge"}},"verify"),{publication:{mode:"verify"}});
  assert.deepEqual(publicationChange(undefined,"manual_merge"),{});
});
test("only explicit finish choices travel through the owner API, never target or publication credentials", async () => {
  const calls=[];
  const api=new ApiClient({url:"https://fixture.example",token:"disposable-test-key-1234567890"},async(_url,options)=>{
    calls.push(JSON.parse(options.body));return new Response(JSON.stringify({project:{id:"project-one"},created:false}));
  });
  await api.createProject({github_repo:"owner/repo",...publicationChange(undefined,"auto_merge")},"new-key");
  const project={publication:{mode:"auto_merge",status:"needs_worker",reason:"No authorized publisher is ready."}};
  await api.updateProject("project-one",{name:"New name",...publicationChange(project,initialFinishChoice(project))},"edit-key");
  await api.updateProject("project-one",publicationChange(project,"verify"),"choice-key");
  assert.deepEqual(calls[0].publication,{mode:"auto_merge"});
  assert.ok(!Object.hasOwn(calls[1],"publication"));
  assert.deepEqual(calls[2].publication,{mode:"verify"});
  for(const call of calls) for(const key of ["target_branch","token","publisher","merge_commands","auto_deploy"]) assert.ok(!Object.hasOwn(call,key));
});

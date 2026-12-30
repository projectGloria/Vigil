const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");

const source = file => readFileSync(join(__dirname, "../src/gui", file), "utf8");
const location = { origin: "https://www.twitch.tv", pathname: "/drops/inventory" };

test("the Drops reader groups benefits by game without changing Twitch's response", async () => {
  const image = "https://static-cdn.jtvnw.net/reward.png";
  const campaigns = [
    { game: {displayName:"Game A"}, timeBasedDrops: [{
      requiredMinutesWatched: 60, self: {currentMinutesWatched: 15},
      benefitEdges: [{benefit:{name:"Item A", imageAssetURL:image}}, {benefit:{name:"Item B"}}]
    }] },
    { game: {name:"Game B"}, timeBasedDrops: [
      {name:"Item C", requiredMinutesWatched: 30, self:{isClaimed:true}},
      {name:"Item D", requiredMinutesWatched: 30},
      {name:"Not timed", requiredMinutesWatched: 0}
    ] }
  ];
  const payload = [{data:{currentUser:{inventory:{dropCampaignsInProgress:campaigns}}}}];
  const response = new Response(JSON.stringify(payload));
  const window = {fetch: async () => response};
  window.top = window;
  const ctx = vm.createContext({window, location, document:{querySelector:()=>null}});
  vm.runInContext(source("inventory-start.js"), ctx);
  const result = await window.fetch("https://gql.twitch.tv/gql");
  assert.deepEqual(await result.json(), payload);
  await new Promise(resolve => setImmediate(resolve));
  const rows = JSON.parse(JSON.stringify(vm.runInContext(source("inventory.js"), ctx)));
  assert.deepEqual(rows.map(r=>[r.game,r.name,r.percent]), [
    ["Game A","Item A",25], ["Game A","Item B",25], ["Game B","Item C",100], ["Game B","Item D",null]
  ]);
  assert.equal(rows[0].image,image);
  assert.equal(rows[1].image,"");
  assert.equal(rows[2].claimed,true);
});

test("rendered progress remains available when the structured inventory is absent", () => {
  const area = { innerText:"Drop 35% complete", querySelectorAll:()=>[] };
  const document = {querySelector:s=>s.startsWith("main") ? area : null};
  const read = () => vm.runInNewContext(source("inventory.js"), {window:{},location,document});
  assert.equal(read()[0].percent,35);
  document.querySelector = () => ({});
  assert.match(read(), /Sign in/);
});

test("rendered Twitch progress reports the full duration without inventing watched minutes", () => {
  const area = {
    innerText:["88% of 1 hour","14% of 6 hours","30% of 1 hour 30 minutes","60% of 45 minutes","50% of 1.5 hours","20% complete","10 / 30 min (33%)"].join("\n"),
    querySelectorAll:()=>[]
  };
  const document = {querySelector:s=>s.startsWith("main") ? area : null};
  const rows = vm.runInNewContext(source("inventory.js"), {window:{},location,document});
  assert.deepEqual(Array.from(rows,r=>r.required),[60,360,90,45,90,undefined,30]);
  assert.equal(rows[0].minutes,undefined);
  assert.equal(rows[6].minutes,10);
});

test("Twitch uses the reward paragraph even for a completed Drop, never the generic icon label", () => {
  const area = {innerText:"Inventory"};
  const cards = [["Feline Gloves",14],["75k Gold Dec 26",100],["Boots",100],[null,43]];
  const bars = cards.map(([name,percent]) => {
    const img = {alt:"Reward Image Icon", src:"https://static-cdn.jtvnw.net/" + percent};
    const progress = name === "Boots" ? "Claimed" : percent === 100 ? "Claim Now" : percent + "% of 6 hours";
    const bar = {closest:()=>null, getAttribute:key=>key==="aria-valuenow" ? String(percent) : null};
    const tile = {
      parentElement:area,contains:node=>node===img,
      querySelector:key=>key==="img" ? img : null,
      querySelectorAll:key=>key==="img" ? [img] : key==="p" ?
        [progress,name].map(innerText=>({innerText})) : [bar]
    };
    bar.parentElement = {
      parentElement:tile,innerText:progress,contains:()=>false,
      querySelector:()=>null,querySelectorAll:key=>key==="img" ? [] : [bar]
    };
    return bar;
  });
  area.querySelectorAll=()=>bars;
  const document={querySelector:s=>s.startsWith("main") ? area : null};
  const rows=vm.runInNewContext(source("inventory.js"),{window:{},location,document});
  assert.deepEqual(Array.from(rows,r=>[r.name,r.percent]),[["Feline Gloves",14],["75k Gold Dec 26",100],["Boots",100],["Drop",43]]);
  assert.equal(rows[1].claimed,false);
  assert.equal(rows[1].claimable,false);
  assert.equal(rows[2].claimed,true);
});

test("Kick rewards preserve server minutes, artwork and game without playing video", async () => {
  const location = {origin:"https://kick.com",pathname:"/drops/rewards",href:"https://kick.com/drops/rewards"};
  const data=[{game:{name:"Game"},rewards:[{name:"Coin",image_url:"https://files.kick.com/coin.png",required_minutes:50,minutes_watched:20}]}];
  const window={fetch:async()=>new Response(JSON.stringify({data}))};
  window.top=window;
  class HTMLMediaElement {play(){assert.fail("media started")}}
  const document={addEventListener(){},querySelector:()=>null};
  const ctx=vm.createContext({window,location,HTMLMediaElement,document,URL});
  vm.runInContext(source("no-media.js"),ctx);
  vm.runInContext(source("inventory-start.js"),ctx);
  await new HTMLMediaElement().play();
  await window.fetch("/api/v1/drops/rewards");
  await new Promise(resolve=>setImmediate(resolve));
  const rows=JSON.parse(JSON.stringify(vm.runInContext(source("inventory.js"),ctx)));
  assert.deepEqual(rows,[{name:"Coin",game:"Game",image:"https://files.kick.com/coin.png",minutes:20,required:50,percent:40,claimed:false}]);
});

test("loading shells never replace a cached result with empty data",()=>{
  const area={innerText:"Loading",querySelectorAll:()=>[]};
  const document={querySelector:s=>s.startsWith("main")?area:null};
  assert.equal(vm.runInNewContext(source("inventory.js"),{window:{},location,document}),null);
});

test("the chat-only script clicks only an enabled bonus on the expected channel",()=>{
  const path="/popout/example/chat";
  let count=0;
  const button={getClientRects:()=>[{}],click:()=>count++};
  const document={querySelector:s=>s.includes("claimable-bonus")?{closest:tag=>tag==="button"&&button}:null};
  function run(armed,pathname=path){
    const script=source("bonus.js").replace("CHANNEL_PATH",JSON.stringify(path)).replace("PLAYER_SCRIPT","{}").replace("ACTIVATE",String(armed));
    return vm.runInNewContext(script,{document,location:{...location,pathname}});
  }
  assert.equal(run(true,"/other"),null);
  assert.equal(run(false).clicked,false);
  assert.equal(run(true).clicked,true);
  button.disabled=true;
  assert.equal(run(true).clicked,false);
  document.querySelector=()=>null;
  assert.equal(run(true).clicked,false);
  assert.equal(count,1);
});

test("claims click only one matching enabled control and respect fresh inventory", () => {
  for (const page of [location, {origin:"https://kick.com", pathname:"/drops/rewards"}]) {
    const reward = {game:"Game", name:"Gloves", percent:100};
    const window = {vigilRewards:[reward]};
    const clicks = [];
    const buttons = [];
    const area = {innerText:"Rewards", querySelectorAll:()=>buttons};
    const document = {querySelector:s=>s.startsWith("main") ? area : null};
    function control(name) {
      const tile = {innerText:name+"\nClaim", parentElement:area, querySelectorAll:()=>[],
        contains:other=>other.parentElement===tile, matches:()=>true, querySelector:()=>null};
      return {parentElement:tile, tagName:"BUTTON", matches:()=>false, innerText:"Claim",
        getAttribute:()=>null, getClientRects:()=>[{}], click:()=>clicks.push(name)};
    }
    const run = () => vm.runInNewContext("((vigilTarget) => "+source("inventory.js")+")("+JSON.stringify(reward)+")",
      {window,location:page,document});
    const read = () => vm.runInNewContext(source("inventory.js"),{window,location:page,document})[0];
    assert.equal(read().claimable,false);
    buttons.push(control("Hat"),control("Gloves"),control("Gloves"));
    assert.equal(read().claimable,false);
    assert.equal(run(),null);
    buttons.pop();
    buttons[1].disabled=true;
    assert.equal(read().claimable,false);
    assert.equal(run(),null);
    buttons[1].disabled=false;
    assert.equal(read().claimable,true);
    window.vigilRewards=[{...reward,claimed:true}];
    assert.equal(read().claimable,false);
    assert.equal(run()[0].claimed,true);
    assert.deepEqual(clicks,[]);
    window.vigilRewards=[reward];
    assert.equal(run(),true);
    assert.equal(run(),null);
    assert.deepEqual(clicks,["Gloves"]);
  }
});

test("only the rendered tile with a live Claim button is actionable at 100%", () => {
  const area = {innerText:"Inventory"};
  const bars = ["Gold","Gloves"].map(name => {
    const img = {alt:name,src:"https://example.com/"+name};
    const bar = {closest:()=>null,getAttribute:key=>key==="aria-valuenow"?"100":null};
    bar.parentElement = {
      parentElement:area,innerText:name,contains:el=>el===img,matches:()=>true,
      querySelector:s=>s==="img"?img:null,
      querySelectorAll:s=>s==="img"?[img]:s==="p"?[{innerText:name}]:[bar]
    };
    return bar;
  });
  const button = {tagName:"BUTTON",innerText:"Claim Now",parentElement:bars[1].parentElement,
    getAttribute:()=>null,matches:()=>false,getClientRects:()=>[{}]};
  area.querySelectorAll=s=>s==="button"?[button]:bars;
  const document={querySelector:s=>s.startsWith("main")?area:null};
  const read=()=>vm.runInNewContext(source("inventory.js"),{window:{},location,document});
  assert.deepEqual(Array.from(read(),r=>[r.name,r.claimable]),[["Gold",false],["Gloves",true]]);
  button.disabled=true;
  assert.deepEqual(Array.from(read(),r=>r.claimable),[false,false]);
});

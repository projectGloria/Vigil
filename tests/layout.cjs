// Run with Node and playwright-core available on NODE_PATH. Uses installed Edge.
const { chromium } = require('playwright-core');
const assert = require('node:assert/strict');
const {resolve} = require('node:path');
const {pathToFileURL} = require('node:url');

(async () => {
  const browser = await chromium.launch({channel:process.env.VIGIL_BROWSER || 'msedge'});
  try {
    for (const scale of [1, 1.25, 1.5]) {
      const page = await browser.newPage({deviceScaleFactor:scale});
      const errors=[];
      page.on('pageerror',e=>errors.push(e.message));
      await page.addInitScript(()=>{
        const rows = Array.from({length:15},(_,i)=>({
          game:i%2?'Hades':'Counter-Strike 2',name:'Reward '+(i+1),percent:70,minutes:42,required:60,
          image:i===0?'https://static-cdn.jtvnw.net/test.png':''
        }));
        Object.assign(rows[3],{percent:100,minutes:60,claimable:true});
        Object.assign(rows[5],{percent:100,minutes:60});
        const p = {enabled:true,channel:'miffoo',channels:['miffoo','a'.repeat(30)],avatars:{},signedIn:true,username:'account',displayName:'MyName',profileImage:'https://static-cdn.jtvnw.net/profile.png',
          balance:12450,sessionEarned:120,elapsedSecs:5072,health:'Active',game:'Counter-Strike 2',inventory:{rows,message:''}};
        window.sample={platforms:{twitch:p,kick:{...p,game:null}},logs:['[10:23:56] [Twitch] Watching miffoo','[10:25:30] [Twitch] Claimed +50','[10:26:10] [Kick] Watching miffoo'],claim:'Claimed +50',playback:'Playing · 160p · muted',options:{twitch_drops:true}};
        window.sent=[];
        window.chrome.webview={addEventListener(_,cb){window.receive=cb;window.update=()=>cb({data:{type:'state',data:window.sample}})},postMessage(raw){
          window.sent.push(JSON.parse(raw));if(JSON.parse(raw).cmd==='init') window.update();
        }};
      });
      await page.route('https://**/*',route=>route.fulfill({contentType:'image/svg+xml',body:'<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><circle cx="20" cy="20" r="15" fill="gold"/></svg>'}));
      await page.goto(pathToFileURL(resolve('src/gui/index.html')).href);
      assert.deepEqual(errors,[]);
      await page.evaluate(()=>{
        receive({data:{type:'navigation',data:{platform:'kick',collapsed:true}}});
        receive({data:{type:'stats',data:['kick','twitch'].map(platform=>({platform,channel:'longname'.repeat(4),totalPoints:12000,watchSecs:500}))}});
      });
      assert.equal(await page.locator('.view.active').getAttribute('id'),'view-kick');
      await page.locator('#collapse').click();
      for (const [width,height] of [[900,828],[1920,1080],[1120,740],[960,540],[780,540],[650,450],[850,370],[560,370]]) {
        await page.setViewportSize({width,height});
        await page.waitForTimeout(240);
        for(const key of ['kick','twitch','channels','accounts','stats','settings']){
          await page.locator('[data-view='+key+']').click();
          const issues=await page.evaluate(()=>{
            const view=document.querySelector('.view.active');
            const bad=[...view.querySelectorAll('button,.row,.metric,.reward-grid,.grid-2,.grid-3,.page-header,.card,select,.drop-item,table,.channel-item,.channel-actions')].filter(el=>el.clientWidth&&el.scrollWidth>el.clientWidth+1).map(el=>el.className+' overflow '+(el.scrollWidth-el.clientWidth));
            if(view.classList.contains('service')){
              if (view.querySelector('header,h1,h2,select,.inventory')) bad.push('obsolete headers or controls');
              if (!view.querySelector('.activity .refresh + .clear')) bad.push('refresh placement');
              if (view.querySelector('.earned').textContent !== '(+120)') bad.push('session gain');
              if (view.querySelector('.profile strong').textContent !== 'MyName' || !view.querySelector('.profile img')?.naturalWidth) bad.push('profile');
              const metrics=view.querySelectorAll('.metric');
              view.querySelectorAll('.identities > *').forEach((el,i)=>{
                if (Math.abs(el.getBoundingClientRect().left-metrics[i].getBoundingClientRect().left)>1) bad.push('alignment');
              });
              const item=view.querySelector('.drop-item').getBoundingClientRect();
              const grid=view.querySelector('.reward-grid').getBoundingClientRect();
              if(item.bottom>grid.bottom+1||item.bottom>innerHeight)bad.push('clipped item '+item.bottom+' grid '+grid.bottom);
              if(document.querySelector('.main').scrollHeight>document.querySelector('.main').clientHeight+1)bad.push('vertical overflow');
              if(!view.querySelector('.drop-art img')?.naturalWidth)bad.push('missing art');
            }
            return bad;
          });
          assert.deepEqual(issues,[],[scale,width,key,...issues].join(" "));
          if(scale===1&&key==='twitch')await page.screenshot({animations:'disabled',path:require('node:os').tmpdir()+'/vigil-'+width+'.png'});
        }
      }
      await page.locator('[data-view=twitch]').click();
      await page.evaluate(()=>{
        Object.assign(sample.platforms.twitch.inventory.rows[1],{minutes:59, percent:98});
        Object.assign(sample.platforms.twitch.inventory.rows[2],{minutes:null, percent:88});
        Object.assign(sample.platforms.twitch.inventory.rows[3],{minutes:null, required:null, percent:100});
        Object.assign(sample.platforms.twitch.inventory.rows[4],{minutes:null, required:null});
        update();
      });
      const labels=page.locator('#view-twitch .drop-meta > :first-child');
      assert.deepEqual((await labels.allTextContents()).slice(0,5),[
        '18 minutes left','1 minute left','≈8 minutes left','Claim','Time unavailable'
      ]);
      const claim = page.locator('#view-twitch .claim-drop');
      assert.equal(await claim.count(),1);
      await claim.locator('svg').click();
      assert.deepEqual(await page.evaluate(()=>sent.at(-1)), {
        cmd:'claim_drop',platform:'twitch',reward:await page.evaluate(()=>sample.platforms.twitch.inventory.rows[3])
      });
      await page.evaluate(()=>{sample.platforms.twitch.inventory.rows[3].claimed=true;update()});
      assert.equal(await claim.count(),0);
      const claimed = page.locator('#view-twitch .drop-claimed');
      assert.deepEqual(await claimed.allTextContents(),['claimed!','claimed!']);
      assert.equal(await claimed.locator('svg').count(),2);
      assert.equal(await claimed.first().evaluate(el=>getComputedStyle(el).color),'rgb(98, 220, 153)');
      await page.evaluate(()=>{sample.claim='Check bonus in Twitch';sample.platforms.twitch.game="Long title ".repeat(12);update()});
      assert.equal(await page.locator('#view-twitch .hero').evaluate(e=>e.scrollWidth<=e.clientWidth),true);
      await page.locator('#win-max').click();
      assert.equal(await page.evaluate(()=>sent.at(-1).cmd),'window_max');
      await page.evaluate(()=>{sample.maximized=true;update()});
      assert.equal(await page.locator('.rz:visible').count(),0);
      await page.locator('[popovertarget]').click();
      await page.locator('#btn-tray').click();
      assert.equal(await page.evaluate(()=>sent.at(-1).cmd),'hide_to_tray');
      await page.locator('#view-twitch .refresh').click();
      assert.deepEqual(await page.evaluate(()=>sent.at(-1)),{cmd:'refresh_inventory',platform:'twitch'});
      assert.equal(await page.locator('#view-twitch .drop-item').count(),15);
      await page.evaluate(()=>{sample.platforms.twitch.game='Racing';update()});
      assert.equal(await page.locator('#view-twitch .category strong').textContent(),'Racing');
      await page.setViewportSize({width:1120,height:740});
      const toggle = page.locator('#view-twitch .activity .plain');
      await toggle.click();
      assert.equal(await toggle.getAttribute('aria-expanded'),'false');
      await page.setViewportSize({width:560,height:370});
      await page.waitForTimeout(100);
      await page.setViewportSize({width:1120,height:740});
      await page.waitForTimeout(250);
      assert.equal(await toggle.getAttribute('aria-expanded'),'false');
      await toggle.click();
      assert.equal(await toggle.getAttribute('aria-expanded'),'true');
      await page.locator('#collapse').click();
      await page.waitForTimeout(250);
      assert.equal(await page.locator('.sidebar').evaluate(e=>e.offsetWidth),60);
      await page.locator('#collapse').click();
      await page.waitForTimeout(250);
      assert.equal(await page.locator('.sidebar').evaluate(e=>e.offsetWidth),200);
      assert.deepEqual(errors,[]);
      assert.equal(await page.evaluate(()=>sent.some(m=>m.cmd.startsWith('watch_toggle'))),false);
      await page.evaluate(()=>{
        sample.logs=Array.from({length:50},(_,i)=>'[10:12:13] [Twitch] balance: '+i);
        sample.logs.push('[10:14:00] [Twitch] Error','[10:14:01] [Twitch] Error','[10:14:02] [Kick] separate');
        update();
      });
      const log=page.locator('#view-twitch .log-body');
      assert.match(await log.textContent(),/Error ×2/);
      assert.doesNotMatch(await log.textContent(),/separate/);
      await log.evaluate(e=>{e.scrollTop=20;e.dispatchEvent(new Event('scroll'))});
      await page.evaluate(()=>{sample.logs.push('[10:15:00] [Twitch] more');update()});
      assert.equal(await log.evaluate(e=>e.scrollTop),20);
      await page.locator('#view-twitch .clear').click();
      assert.deepEqual(await page.evaluate(()=>sent.at(-1)),{cmd:'logs_clear',platform:'twitch'});
      assert.deepEqual(errors,[]);
      console.log('Checked',scale);
      await page.close();
    }
  } finally {await browser.close()}
})().catch(e=>{console.error(e);process.exitCode=1});

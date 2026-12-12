const KEY='xb-branding';
export function cachedBranding():{app_name?:string;logo?:string}{try{return JSON.parse(localStorage.getItem(KEY)||'{}')}catch{return{}}}
export function cacheBranding(app_name?:string|null,logo?:string|null){try{const cur=cachedBranding();const next={app_name:app_name?.trim()||cur.app_name,logo:logo?.trim()||cur.logo};localStorage.setItem(KEY,JSON.stringify(next));if(next.app_name)document.title=next.app_name}catch{}}

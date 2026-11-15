#[cfg(test)] mod responsive_tests{
 use super::*;
 #[test]fn widgets_reflow_to_requested_bounds(){
  for(width,height)in[(960,160),(360,720),(600,400)]{for kind in[Kind::Chat,Kind::NowPlaying,Kind::Sports,Kind::SubGoal]{let mut s=Settings{kind,label:kind.label().into(),layout_width:width,layout_height:height,..Default::default()};s.music.automatic=false;let frame=preview(&s,true).unwrap();assert_eq!((frame.width,frame.height),(width,height));assert_eq!(frame.rgba.len(),(width*height*4)as usize);assert!(frame.rgba.chunks_exact(4).any(|p|p[3]>0));if let Ok(dir)=std::env::var("ROSORAH_RESPONSIVE_QA"){std::fs::create_dir_all(&dir).unwrap();image::save_buffer(std::path::Path::new(&dir).join(format!("{kind:?}-{width}-{height}.png")),&frame.rgba,width,height,image::ColorType::Rgba8).unwrap();}}}
 }
 #[test]fn ticker_pins_the_league_passing_its_left_edge(){
  let body=["NBA · BOS 108 – 102 NYK · Q4 · 2:14","NBA · LAL 99 – 101 GSW · Final","NFL · KC 24 – 17 BUF · Half","NFL · DAL 10 – 3 PHI · Q2"].join(TICKER_GAP);
  assert_eq!(ticker_groups(&body).iter().map(|(l,g)|(*l,g.len())).collect::<Vec<_>>(),[("NBA",2),("NFL",2)]);
  assert!(ticker_groups("No matching games yesterday, today or tomorrow").is_empty());
  let mut s=Settings{kind:Kind::Sports,label:Kind::Sports.label().into(),layout_width:1920,layout_height:96,..Default::default()};s.sports.layout=ScoreLayout::Ticker;
  for (i,t) in [0.,4.,8.,12.,16.,20.,24.,28.].into_iter().enumerate(){let frame=responsive_sports(&s,&format!("Sports\n{body}"),t);assert_eq!((frame.width,frame.height),(1920,96));if let Ok(dir)=std::env::var("ROSORAH_RESPONSIVE_QA"){std::fs::create_dir_all(&dir).unwrap();image::save_buffer(std::path::Path::new(&dir).join(format!("ticker-{i}.png")),&frame.rgba,frame.width,frame.height,image::ColorType::Rgba8).unwrap();}}
 }
 #[test]fn sports_strip_keeps_its_full_width(){
  for layout in[ScoreLayout::Ticker,ScoreLayout::Cards,ScoreLayout::Board]{let mut s=Settings{kind:Kind::Sports,label:Kind::Sports.label().into(),layout_width:1920,layout_height:96,..Default::default()};s.sports.layout=layout;let rows=if layout==ScoreLayout::Board{"NBA · BOS 108 – 102 NYK · Q4 · 2:14\nNFL · KC 24 – 17 BUF · Half\nNBA · LAL 99 – 101 GSW · Final"}else{"NBA · BOS 108 – 102 NYK · Q4 · 2:14"};let frame=responsive_sports(&s,&format!("Sports · Sample scores\n{rows}"),0.);assert_eq!((frame.width,frame.height),(1920,96));assert!(frame.rgba.chunks_exact(4).any(|p|p[3]>0));if let Ok(dir)=std::env::var("ROSORAH_RESPONSIVE_QA"){std::fs::create_dir_all(&dir).unwrap();image::save_buffer(std::path::Path::new(&dir).join(format!("strip-{layout:?}.png")),&frame.rgba,frame.width,frame.height,image::ColorType::Rgba8).unwrap();}}
 }
}


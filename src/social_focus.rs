//! Focus membership of the currently rendered Social subview, never backend availability.
use crate::generated::App;
use slint::Model;
use std::collections::HashSet;
pub(super) fn targets(ui:&App)->HashSet<i32>{
 let mut ids=HashSet::from([1060]);let detail=ui.get_social_in_detail();let tab=ui.get_social_tab();let own=ui.get_social_profile_is_own();
 if ui.get_expanded_profile(){ids.insert(9401);}
 if ui.get_social_party_pick_open(){
  ids.insert(9400);ids.insert(14202);ids.insert(9468);
  if ui.get_social_party_pick_can_invite(){ids.insert(9469);}
  ids.extend(ui.get_social_party_pick_friends().iter().filter(|row|row.enabled).map(|row|row.focus_id));
  return ids;
 }
 if detail{ids.insert(9400);}if !ui.get_expanded_profile()&&(!detail||(tab=="profile"&&own)){ids.extend(ui.get_social_tabs().iter().map(|r|r.focus_id));}
 if tab=="profile" {
   if ui.get_social_full_profile_enabled(){ids.insert(9448);}
  if ui.get_social_profile_failed(){ids.insert(9446);}
  if (ui.get_expanded_profile()||own)&&ui.get_social_profile_games_failed(){ids.insert(9447);}
 }
  match tab.as_str(){
   "friends" if ui.get_social_requests_view()=>{
      if ui.get_social_request_actions(){
          ids.extend((0..ui.get_social_people().row_count()).flat_map(|i|[18000+i as i32*2,18001+i as i32*2]));
      }
      if !ui.get_social_request_busy()&&!ui.get_people_list_busy()
          && (ui.get_people_list_retry()||(!ui.get_social_request_actions()&&!ui.get_social_request_status().is_empty())) {ids.insert(9451);}
   },
   "party" if ui.get_social_signed_in()=>{
     if ui.get_social_party_refresh_ready(){ids.insert(9454);}
      if ui.get_social_party_recipient_can_choose(){ids.insert(9463);}
      if ui.get_social_party_recipient_can_send(){ids.insert(9464);}
     ids.extend(ui.get_social_party_actions().iter().filter(|row|row.enabled).map(|row|row.focus_id));
   },
   "friends" if !detail||ui.get_social_choosing_chat()=>{
     if ui.get_social_signed_in() && !ui.get_social_choosing_chat(){
          if !ui.get_social_stream_visible(){ids.insert(9411);}
          if ui.get_social_party_strip_visible()&&ui.get_social_stream_visible(){
              ids.extend(ui.get_social_party_strip_actions().iter().filter(|row|row.enabled).map(|row|row.focus_id));
          }
          if ui.get_social_stream_visible(){
              ids.extend(ui.get_social_inbox().iter().filter(|row|row.enabled).flat_map(|row|[row.focus_id,row.menu_id,row.party_id]).filter(|id|*id>0));
          }
          if ui.get_people_list_enabled(){
              if !ui.get_social_busy(){ids.insert(9471);}
             ids.insert(9472);
         }
     }
    if !detail && ui.get_social_signed_in(){
        ids.extend(ui.get_social_incoming_invites().iter().filter(|row|row.enabled).map(|row|row.focus_id));
        for person in ui.get_social_people().iter().filter(|p|p.pinned) {
            if person.invite.enabled { ids.insert(person.invite.focus_id); }
        }
    }
    if !detail&&ui.get_social_signed_in(){for row in ui.get_social_runtime_outgoing().iter().filter(|r|r.choosing){
        if row.can_choose{ids.insert(row.select_id);}if row.can_send{ids.insert(row.send_id);}if row.enabled{ids.insert(row.cancel_id);}
    }}
     ids.insert(14201);if ui.get_people_list_enabled(){ids.insert(9450);}if ui.get_people_list_retry(){ids.insert(9451);}for person in ui.get_social_people().iter(){ids.extend([person.focus_id,person.menu_id,person.party_id].into_iter().filter(|id|*id>0));}},
  "chats" if !detail=>{ids.insert(9411);ids.extend(ui.get_social_inbox().iter().filter(|r|r.enabled).map(|r|r.focus_id));},
  "chats"=>{ids.extend(ui.get_social_chat_invites().iter().filter(|row|row.enabled).map(|row|row.focus_id));if ui.get_chat_pop_out_enabled(){ids.insert(9452);}if !ui.get_social_loading_active()&&!ui.get_social_chat_sending(){ids.insert(9200);}ids.insert(14200);if !ui.get_social_chat_sending()&&(1..=256).contains(&ui.get_social_chat_typed()){ids.insert(9931);}},
  "profile" if !own=>{
     if !ui.get_social_profile_party_session().is_empty(){ids.insert(9456);}
    if ui.get_relationship_message_allowed(){ids.insert(9420);if ui.get_profile_pop_out_enabled(){ids.insert(9453);}}
    if ui.get_relationship_can_refresh(){ids.insert(9440);}
    if !ui.get_relationship_confirm().is_empty(){ids.extend([9441,9442]);}
    ids.extend(ui.get_relationship_actions().iter().filter(|row|row.enabled).map(|row|row.focus_id));
   },_=>(),
 }ids
}

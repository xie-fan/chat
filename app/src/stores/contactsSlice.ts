import type { StateCreator } from "zustand";
import type { ConversationView, FriendView, RequestsView } from "../types";

export interface ContactsState {
  friends: FriendView[];
  friendsLoaded?: boolean;
  requests: RequestsView;
}

export const initialContactsState = (): ContactsState => ({
  friends: [],
  friendsLoaded: false,
  requests: { incoming: [], outgoing: [] },
});

export function createContactsSlice<S extends ContactsState>(): StateCreator<
  S,
  [],
  [],
  ContactsState
> {
  return () => initialContactsState();
}

export function isReadonlyDm(
  conv: ConversationView,
  s: Pick<ContactsState, "friends" | "friendsLoaded">,
): boolean {
  return (
    conv.kind === "dm" &&
    !!conv.peer &&
    s.friendsLoaded === true &&
    !s.friends.some((f) => f.user.id === conv.peer!.id)
  );
}

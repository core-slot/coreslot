#![allow(unused_variables)]

use crate::errors::StateError;
use crate::spec::TicketId;
use crate::store::Store;
use crate::store::layout::Entry;
use crate::wire::bodies::Ticket;
use crate::wire::names::TicketName;

pub struct TicketLock {}

pub struct HoldLock {}

impl Store {
    pub fn publish_ticket(
        &self,
        t: &Ticket,
        order_key: u64,
    ) -> Result<(TicketName, TicketLock), StateError> {
        todo!()
    }
    pub fn publish_request(
        &self,
        e: Entry,
        id: &TicketId,
        body: &[u8],
    ) -> Result<bool, StateError> {
        todo!()
    }
}

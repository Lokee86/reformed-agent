impl Gateway {
    /// DM check → session lookup → agent loop → response.
    pub async fn route_message(&self, incoming: &IncomingMessage) -> Result<(), GatewayError> {
        self.route_message_from_sender(incoming, IncomingSender::human())
            .await
    }

    fn build_reserved_replay(&self, reservation: PendingHeadReservation) -> ReservedReplay {
        let (incoming, sender) = Self::busy_event_to_incoming_with_sender(*reservation.event);
        let guard = PendingHeadGuard::new(
            Arc::clone(&self.busy_sessions),
            reservation.session_key,
            reservation.token,
            reservation.origin_generation,
        );
        ReservedReplay {
            incoming,
            sender,
            guard,
        }
    }

    async fn reserve_next_drain_event(
        &self,
        drain: &DrainState,
        drained_turns: usize,
    ) -> Option<ReservedReplay> {
        let permit_key = drain.owned_permit.as_ref()?.session_key().to_string();
        let reservation = {
            let mut busy = self.busy_sessions.write().await;
            busy.reserve_next_pending(&permit_key)
        }?;
        let replay = self.build_reserved_replay(reservation);
        if drained_turns > 0 && drained_turns.is_multiple_of(DRAIN_YIELD_INTERVAL) {
            tokio::task::yield_now().await;
        }
        Some(replay)
    }

    async fn reservation_invalidated(&self, session_key: &str, drain: &DrainState) -> bool {
        let Some(guard) = drain.active_reservation.as_ref() else {
            return false;
        };
        let busy = self.busy_sessions.read().await;
        !busy.is_reservation_valid(session_key, guard.token())
    }

    fn replay_origin_mismatched(admission: &SessionAdmission, drain: &DrainState) -> bool {
        drain
            .active_reservation
            .as_ref()
            .and_then(PendingHeadGuard::origin_generation)
            .is_some_and(|origin| origin != &admission.generation)
    }

    /// Route an incoming message with platform-provided sender metadata.
    ///
    /// Runs the per-session drain in the caller's task because `Gateway` has no
    /// owned handle behind `&self`; caller cancellation drops [`ActiveTurnGuard`]
    /// and [`PendingHeadGuard`] to clear `active`, preserve queued/steered work,
    /// revoke unused approval grants, and release the session permit cleanly.
    pub async fn route_message_from_sender(
        &self,
        incoming: &IncomingMessage,
        sender: IncomingSender,
    ) -> Result<(), GatewayError> {
        let (mut current, mut current_sender) = (incoming.clone(), sender);
        let mut drain = DrainState {
            active_reservation: None,
            owned_permit: None,
        };
        let (mut drained_turns, mut first_error) = (0usize, None::<GatewayError>);

        loop {
            let step = self
                .route_message_once_from_sender(&current, current_sender, &mut drain)
                .await;
            match step {
                Ok(RouteStep::SwapReplay(replay)) => {
                    (current, current_sender) = (replay.incoming, replay.sender);
                    drain.active_reservation = Some(replay.guard);
                    continue;
                }
                Ok(RouteStep::CompletedTurn { error }) => {
                    if let Some(err) = error {
                        first_error.get_or_insert(err);
                    }
                    drained_turns += 1;
                }
                Ok(RouteStep::Done) => {}
                Err(err) => {
                    first_error.get_or_insert(err);
                }
            }
            if let Some(guard) = drain.active_reservation.take() {
                guard.consume().await;
            }
            let Some(next) = self.reserve_next_drain_event(&drain, drained_turns).await else {
                break;
            };
            (current, current_sender) = (next.incoming, next.sender);
            drain.active_reservation = Some(next.guard);
        }
        drop(drain);
        first_error.map_or(Ok(()), Err)
    }

    async fn admit_session_with_lifecycle(
        &self,
        incoming: &IncomingMessage,
        session_key: &str,
    ) -> Result<SessionAdmission, GatewayError> {
        let registry = self.hook_registry.read().await.clone();
        let mut admission = self
            .session_manager
            .admit_session(
                &incoming.platform,
                &incoming.chat_id,
                &incoming.user_id,
                self.browser_retirer.as_ref(),
            )
            .await
            .map_err(|error| GatewayError::Platform(error.to_owned()))?;
        if let Some(registry) = registry {
            let transition =
                std::mem::replace(&mut admission.transition, SessionTransition::Existing);
            if !matches!(transition, SessionTransition::Existing) {
                let (incoming, session_key) = (incoming.clone(), session_key.to_string());
                // Once admission commits, the full hook sequence survives a cancelled route.
                let _ = tokio::spawn(async move {
                    Self::run_admission_lifecycle(&registry, &incoming, &session_key, transition)
                        .await;
                })
                .await;
            }
        }
        Ok(admission)
    }

    async fn send_busy_ack_if_enabled(
        &self,
        incoming: &IncomingMessage,
        ack: Option<String>,
    ) -> Result<(), GatewayError> {
        if let Some(ack) = ack.filter(|_| self.config.display.busy_ack_enabled()) {
            self.send_message_threaded(
                &incoming.platform,
                &incoming.chat_id,
                &ack,
                None,
                Self::reply_thread_id(incoming),
            )
            .await?;
        }
        Ok(())
    }

    async fn step_turn_admission(
        &self,
        req: TurnClaimRequest<'_>,
        generation: &SessionGeneration,
        permit_step: (Option<SessionFencePermit>, Option<u64>),
    ) -> TurnAdmission {
        let event =
            Self::incoming_to_busy_event_with_sender(req.incoming, req.turn_text, req.sender);
        let input = TurnInput {
            event,
            mode: self.busy_input_mode(),
            origin_generation: Some(generation.clone()),
        };
        let mut busy = self.busy_sessions.write().await;
        match permit_step {
            (Some(permit), Some(token)) => busy.enter_reserved_turn_with_permit(permit, token),
            (Some(permit), None) => busy.enter_turn_with_permit(permit, input),
            (None, _) => busy.try_enter_turn(req.session_key, input),
        }
    }

    fn take_matching_owned_permit(
        owned_permit: &mut Option<SessionFencePermit>,
        session_key: &str,
    ) -> Option<SessionFencePermit> {
        if owned_permit
            .as_ref()
            .is_some_and(|p| p.session_key() == session_key)
        {
            owned_permit.take()
        } else {
            None
        }
    }

    fn disarm_active_reservation(drain: &mut DrainState) {
        if let Some(mut guard) = drain.active_reservation.take() {
            guard.disarm();
        }
    }

    async fn resolve_acquired_turn(
        &self,
        req: TurnClaimRequest<'_>,
        drain: &mut DrainState,
        step: TurnAdmission,
    ) -> Result<Result<ClaimedTurn, SessionFenceWaiter>, GatewayError> {
        match step {
            TurnAdmission::Handled(decision) => {
                Self::disarm_active_reservation(drain);
                self.send_busy_ack_if_enabled(req.incoming, decision.ack)
                    .await?;
                Ok(Ok(ClaimedTurn::Handled))
            }
            TurnAdmission::Invalidated(permit) => {
                Self::disarm_active_reservation(drain);
                let _ = drain.owned_permit.get_or_insert(permit);
                Ok(Ok(ClaimedTurn::Handled))
            }
            TurnAdmission::Acquired {
                permit,
                reserved_head,
            } => {
                if let Some(res) = reserved_head {
                    let _ = drain.owned_permit.get_or_insert(permit);
                    return Ok(Ok(ClaimedTurn::SwapReplay(self.build_reserved_replay(res))));
                }
                Self::disarm_active_reservation(drain);
                let guard = ActiveTurnGuard::new(
                    Arc::clone(&self.busy_sessions),
                    req.session_key.to_string(),
                    permit,
                );
                Ok(Ok(ClaimedTurn::Active(guard)))
            }
            TurnAdmission::Contended(waiter) => Ok(Err(waiter)),
        }
    }

    async fn claim_turn_for_session(
        &self,
        req: TurnClaimRequest<'_>,
        drain: &mut DrainState,
        admission: &mut SessionAdmission,
    ) -> Result<ClaimedTurn, GatewayError> {
        let mut waited_permit =
            Self::take_matching_owned_permit(&mut drain.owned_permit, req.session_key);
        let mut reserved_token = waited_permit
            .is_some()
            .then(|| {
                drain
                    .active_reservation
                    .as_ref()
                    .map(PendingHeadGuard::token)
            })
            .flatten();
        loop {
            let step = self
                .step_turn_admission(
                    req,
                    &admission.generation,
                    (waited_permit.take(), reserved_token.take()),
                )
                .await;
            match self.resolve_acquired_turn(req, drain, step).await? {
                Ok(claimed) => return Ok(claimed),
                Err(waiter) => {
                    waited_permit = Some(waiter.wait().await);
                    *admission = self
                        .admit_session_with_lifecycle(req.incoming, req.session_key)
                        .await?;
                }
            }
        }
    }

    async fn claim_turn_or_approval(
        &self,
        req: TurnClaimRequest<'_>,
        drain: &mut DrainState,
        admission: &mut SessionAdmission,
    ) -> Result<ClaimedTurn, GatewayError> {
        if let Some(expected_request_id) = req.approval_request_id {
            let approval_req = ApprovalTurnRequest {
                incoming: req.incoming,
                session_key: req.session_key,
                generation: &admission.generation,
                expected_request_id,
            };
            return Ok(
                match self
                    .claim_and_resolve_approval_turn(approval_req, drain)
                    .await?
                {
                    Some(guard) => ClaimedTurn::Active(guard),
                    None => ClaimedTurn::Handled,
                },
            );
        }
        self.claim_turn_for_session(req, drain, admission).await
    }

    async fn claim_exclusive_approval_turn(
        &self,
        session_key: &str,
        owned_permit: &mut Option<SessionFencePermit>,
    ) -> ActiveTurnGuard {
        let mut waited_permit = Self::take_matching_owned_permit(owned_permit, session_key);
        loop {
            let step = {
                let mut busy = self.busy_sessions.write().await;
                match waited_permit.take() {
                    Some(permit) => busy.enter_exclusive_turn_with_permit(permit),
                    None => busy.try_claim_exclusive_turn(session_key),
                }
            };
            match step {
                Ok(permit) => {
                    return ActiveTurnGuard::new(
                        Arc::clone(&self.busy_sessions),
                        session_key.to_string(),
                        permit,
                    );
                }
                Err(waiter) => {
                    waited_permit = Some(waiter.wait().await);
                }
            }
        }
    }

    async fn claim_and_resolve_approval_turn(
        &self,
        req: ApprovalTurnRequest<'_>,
        drain: &mut DrainState,
    ) -> Result<Option<ActiveTurnGuard>, GatewayError> {
        let mut turn_guard = self
            .claim_exclusive_approval_turn(req.session_key, &mut drain.owned_permit)
            .await;
        let resolution = self
            .session_manager
            .with_current_generation(req.session_key, Some(req.generation.clone()), || {
                hermes_tools::gateway_approval::approve_request(
                    req.session_key,
                    &req.incoming.user_id,
                    req.expected_request_id,
                )
            })
            .await;
        if let Some(reply) = Self::approval_rejection_reply(resolution) {
            let permit = turn_guard.complete(ProcessingOutcome::Cancelled).await;
            let _ = drain.owned_permit.get_or_insert(permit);
            self.send_message_threaded(
                &req.incoming.platform,
                &req.incoming.chat_id,
                reply,
                None,
                Self::reply_thread_id(req.incoming),
            )
            .await?;
            return Ok(None);
        }
        turn_guard.mark_approval_granted(Arc::clone(&self.session_manager), req.generation.clone());
        Ok(Some(turn_guard))
    }

    async fn deliver_fenced_turn(
        &self,
        turn: TurnDeliveryContext<'_>,
        turn_guard: &mut ActiveTurnGuard,
    ) -> Result<(), GatewayError> {
        let session_key = turn.session_key;
        let generation = turn.generation.clone();
        let turn_started = std::time::Instant::now();
        let result = self
            .route_agent_turn(turn, self.config.streaming_enabled)
            .await;
        // A command approval is good only for the turn that retries it.
        self.session_manager
            .with_current_generation(session_key, Some(generation), || {
                hermes_tools::gateway_approval::end_turn(session_key, turn_started);
            })
            .await;
        turn_guard.clear_approval_grant();
        result
    }
}

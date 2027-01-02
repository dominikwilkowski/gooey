use {
	super::Session,
	crate::{jj, vcs},
	gpui::{AppContext, Context},
};

/// what a fetch or git did to changes of mine, which jj itself says nothing about
impl Session {
	/// looks for it in the background once the repository is in another state than at the last look, where only an
	/// operation that can have caused it makes more work than reading what the newest ones were
	pub(super) fn look_back(&mut self, cx: &mut Context<Self>) {
		let (vcs::Repository::Jj(jj), Some(now)) = (&self.repository, &self.operation) else {
			return;
		};
		// one at a time, and the end of it looks again where there is more
		if self.looking_back.is_some() || self.left_behind.operation.as_ref() == Some(now) {
			return;
		}
		let (jj, now, since) = (jj.clone(), now.clone(), self.left_behind.clone());
		self.looking_back = Some(cx.spawn(async move |this, cx| {
			let looked = {
				let (now, since) = (now.clone(), since.clone());
				cx.background_spawn(async move { jj.left_behind(now, since).await }).await
			};
			// the session may be gone by now
			this
				.update(cx, |this, cx| {
					this.looking_back = None;
					// where it can't be told nothing is suggested, and the next operation is another chance
					this.left_behind = looked.unwrap_or(jj::Found { operation: Some(now), waiting: Vec::new(), ..since });
					cx.notify();
					this.look_back(cx);
				})
				.ok();
		}));
	}

	/// what waits for a decision since a fetch or since something that git did
	pub fn left_behind(&self) -> &[jj::About] {
		&self.left_behind.waiting
	}

	#[cfg(test)]
	pub fn has_looked_back(&self) -> bool {
		self.operation.is_some() && self.left_behind.operation == self.operation
	}

	/// keeps something as it is from now on, which is not brought up again
	pub fn let_be(&mut self, about: &jj::About, cx: &mut Context<Self>) {
		if let vcs::Repository::Jj(jj) = &self.repository
			&& let Err(failure) = jj.leave(about)
		{
			self.report_failure(failure, cx);
		}
		self.left_behind.waiting.retain(|waiting| waiting != about);
		cx.notify();
	}
}

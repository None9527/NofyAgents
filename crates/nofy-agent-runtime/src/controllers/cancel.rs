use super::*;
use crate::runtime_contract::ChildCancelResumeCommand;

impl ControllerBinding {
    fn cancel_accepted(
        saved: &Saved,
        command: &ChildCancelResumeCommand,
    ) -> Result<bool, ControlPreflightError> {
        if saved.commands.contains_key(&command.command_id) {
            return Err(ControlPreflightError::rejected_checkpoint(
                "control command ID belongs to another command kind".into(),
            ));
        }
        match saved.cancel_commands.get(&command.command_id) {
            None => Ok(false),
            Some(old) if old == command => Ok(true),
            Some(_) => Err(ControlPreflightError::rejected_checkpoint(
                "cancel resume command cannot change".into(),
            )),
        }
    }
    pub async fn accepted_cancel(
        &self,
        command: &ChildCancelResumeCommand,
    ) -> Result<bool, ControlPreflightError> {
        let (_, saved) = self.load().await?;
        Self::cancel_accepted(&saved, command)
    }
    pub async fn prepared_cancel_replay(
        &self,
        command: &ChildCancelResumeCommand,
    ) -> Result<Option<crate::runtime_contract::PreparedControl>, ControlPreflightError> {
        let (revision, saved) = self.load().await?;
        Ok(Self::cancel_accepted(&saved, command)?.then(|| {
            self.prepared_control(
                crate::runtime_contract::RunControlCommand::ResumeChildCancel(command.clone()),
                revision,
                None,
            )
        }))
    }
    pub async fn prepare_cancel(
        &self,
        command: &ChildCancelResumeCommand,
        root: &str,
        path: &[String],
        graphs: &[GraphRoute],
        hooks: &[HookRoute],
    ) -> Result<crate::runtime_contract::PreparedControl, ControlPreflightError> {
        let (revision, mut saved) = self.load().await?;
        let control =
            crate::runtime_contract::RunControlCommand::ResumeChildCancel(command.clone());
        if Self::cancel_accepted(&saved, command)? {
            return Ok(self.prepared_control(control, revision, None));
        }
        if command.command_id.trim().is_empty()
            || command.command_id.len() > 256
            || command.through == 0
            || command.through > i64::MAX as u64
            || path.is_empty()
            || path.len() > 128
            || saved.commands.len() + saved.cancel_commands.len() >= 8192
        {
            return Err(ControlPreflightError::rejected_checkpoint(
                "invalid cancel resume command or capacity exceeded".into(),
            ));
        }
        advance(&mut saved, root, path, graphs, hooks)?;
        saved.targets.remove(&command.address.run_id);
        saved.cancels.insert(
            command.address.run_id.clone(),
            CancelResume {
                address: command.address.clone(),
                through: command.through,
            },
        );
        saved
            .cancel_commands
            .insert(command.command_id.clone(), command.clone());
        let checkpoint = self.build_checkpoint(revision, saved)?;
        Ok(self.prepared_control(control, revision, Some(checkpoint)))
    }
}

// Keep desktop & Explorer right-click clean, deduplicated, and pure Chinese.

// Hide rarely used legacy Windows entries
modify(mode=mode.multiple
	where=this.id(id.restore_previous_versions, id.cast_to_device)
	vis=vis.remove)

// Desktop blank-area cleanup: fold noisy third-party dev/driver items into "更多工具"
modify(type="desktop" mode=mode.multiple
	find="Git GUI*|Git Bash*|Visual Studio*|Alma*|NVIDIA*"
	menu="更多工具")

// Secondary file/folder actions neatly grouped under "更多工具"
modify(mode=mode.multiple
	where=this.id(
		id.send_to,
		id.share,
		id.create_shortcut,
		id.rotate_left,
		id.rotate_right,
		id.map_network_drive,
		id.disconnect_network_drive,
		id.format,
		id.eject,
		id.give_access_to,
		id.include_in_library,
		id.print
	)
	menu="更多工具")

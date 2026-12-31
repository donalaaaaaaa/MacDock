// Keep desktop & Explorer right-click clean, crisp in dark glass, and pure Chinese.

// Hide rarely used legacy Windows entries
modify(mode=mode.multiple
	where=this.id(id.restore_previous_versions, id.cast_to_device)
	vis=vis.remove)

// Fix dark/missing icons on Chinese Windows 11 Light Mode when using dark glass theme
modify(mode=mode.multiple find='共享*' image=icon.share)
modify(mode=mode.multiple find='打开文件位置*' image=icon.open_file_location)
modify(mode=mode.multiple find='打开新窗口*' image=icon.open_new_window)
modify(mode=mode.multiple find='打开方式*' image=icon.open_with)
modify(mode=mode.multiple find='固定到*开始*' image=icon.pin_to_start)
modify(mode=mode.multiple find='从*开始*取消固定*' image=icon.unpin_from_start)
modify(mode=mode.multiple find='卸载*' image=icon.delete)
modify(type='file|dir' mode=mode.single find='"打开"|打开(*' image=\uE197)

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

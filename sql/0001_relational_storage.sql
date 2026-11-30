-- CreateTable
CREATE TABLE `StorageKey` (
    `name` VARCHAR(64) NOT NULL,

    PRIMARY KEY (`name`)
) ENGINE=InnoDB DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;

-- CreateTable
CREATE TABLE `ChannelConfig` (
    `key` VARCHAR(64) NOT NULL,
    `position` INTEGER NOT NULL,
    `name` LONGTEXT NOT NULL,
    `value` LONGTEXT NOT NULL,

    PRIMARY KEY (`key`, `position`)
) ENGINE=InnoDB DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;

-- CreateTable
CREATE TABLE `RoleConfig` (
    `key` VARCHAR(64) NOT NULL,
    `position` INTEGER NOT NULL,
    `name` LONGTEXT NOT NULL,
    `value` LONGTEXT NOT NULL,

    PRIMARY KEY (`key`, `position`)
) ENGINE=InnoDB DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;

-- CreateTable
CREATE TABLE `GoogleFolder` (
    `key` VARCHAR(64) NOT NULL,
    `position` INTEGER NOT NULL,
    `name` LONGTEXT NOT NULL,
    `value` LONGTEXT NOT NULL,

    PRIMARY KEY (`key`, `position`)
) ENGINE=InnoDB DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;

-- CreateTable
CREATE TABLE `ReactionMessage` (
    `key` VARCHAR(64) NOT NULL,
    `position` INTEGER NOT NULL,
    `id` TEXT NOT NULL,
    `messageId` TEXT NOT NULL,
    `channelId` TEXT NOT NULL,
    `guildId` TEXT NOT NULL,
    `title` LONGTEXT NOT NULL,
    `createdAt` BIGINT NOT NULL,
    `updatedAt` BIGINT NOT NULL,
    `createdBy` TEXT NOT NULL,

    PRIMARY KEY (`key`, `position`)
) ENGINE=InnoDB DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;

-- CreateTable
CREATE TABLE `ReactionEntry` (
    `key` VARCHAR(64) NOT NULL,
    `messagePosition` INTEGER NOT NULL,
    `position` INTEGER NOT NULL,
    `emoji` TEXT NOT NULL,
    `roleId` TEXT NOT NULL,
    `emojiId` TEXT NULL,
    `emojiName` TEXT NULL,
    `emojiAnimated` BOOLEAN NULL,

    PRIMARY KEY (`key`, `messagePosition`, `position`)
) ENGINE=InnoDB DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;

-- CreateTable
CREATE TABLE `LevelIdentity` (
    `key` VARCHAR(64) NOT NULL,
    `guildId` VARCHAR(20) NOT NULL,
    `channelId` VARCHAR(20) NOT NULL,
    `messageId` VARCHAR(20) NULL,
    `creationPending` BOOLEAN NULL,

    PRIMARY KEY (`key`)
) ENGINE=InnoDB DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;

-- CreateTable
CREATE TABLE `LevelUser` (
    `key` VARCHAR(64) NOT NULL,
    `userId` VARCHAR(20) NOT NULL,
    `xp` LONGTEXT NOT NULL,
    `voiceMinutes` LONGTEXT NOT NULL,

    PRIMARY KEY (`key`, `userId`)
) ENGINE=InnoDB DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;

-- AddForeignKey
ALTER TABLE `ChannelConfig` ADD CONSTRAINT `ChannelConfig_key_fkey` FOREIGN KEY (`key`) REFERENCES `StorageKey`(`name`) ON DELETE CASCADE ON UPDATE CASCADE;

-- AddForeignKey
ALTER TABLE `RoleConfig` ADD CONSTRAINT `RoleConfig_key_fkey` FOREIGN KEY (`key`) REFERENCES `StorageKey`(`name`) ON DELETE CASCADE ON UPDATE CASCADE;

-- AddForeignKey
ALTER TABLE `GoogleFolder` ADD CONSTRAINT `GoogleFolder_key_fkey` FOREIGN KEY (`key`) REFERENCES `StorageKey`(`name`) ON DELETE CASCADE ON UPDATE CASCADE;

-- AddForeignKey
ALTER TABLE `ReactionMessage` ADD CONSTRAINT `ReactionMessage_key_fkey` FOREIGN KEY (`key`) REFERENCES `StorageKey`(`name`) ON DELETE CASCADE ON UPDATE CASCADE;

-- AddForeignKey
ALTER TABLE `ReactionEntry` ADD CONSTRAINT `ReactionEntry_key_messagePosition_fkey` FOREIGN KEY (`key`, `messagePosition`) REFERENCES `ReactionMessage`(`key`, `position`) ON DELETE CASCADE ON UPDATE CASCADE;

-- AddForeignKey
ALTER TABLE `LevelIdentity` ADD CONSTRAINT `LevelIdentity_key_fkey` FOREIGN KEY (`key`) REFERENCES `StorageKey`(`name`) ON DELETE CASCADE ON UPDATE CASCADE;

-- AddForeignKey
ALTER TABLE `LevelUser` ADD CONSTRAINT `LevelUser_key_fkey` FOREIGN KEY (`key`) REFERENCES `LevelIdentity`(`key`) ON DELETE CASCADE ON UPDATE CASCADE;

